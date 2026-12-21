//! 设置面板的渲染与键位回归：用 `TestBackend` 驱动，不起内核也不碰配置。
//!
//! 覆盖：两栏与准星边框、焦点在两栏之间的转移、上下文候选下拉（含高亮底色）、
//! 工具开关行的状态文本、状态行回填、窄终端下的左栏收缩。

use crossterm::event::KeyCode;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;
use ratatui::Terminal;

use omnicrawl_tui::ui::settings::render::helpers::left_column_width;
use omnicrawl_tui::ui::settings::{
    BackgroundValues, ChannelRow, DecisionRow, DecisionSwitchRow, DropdownField, FieldValue, Focus,
    FormKind, HitAction, WorklogRow, MemoryRow, ModelParamRow, Pane, SettingsChange,
    SettingsEvent, SettingsState, SettingsValues, SubagentRow, ToolSwitchRow, TtsValues, VisionModelRef,
};

const WIDTH: u16 = 100;
const HEIGHT: u16 = 30;
const LEFT_COLUMN_WIDTH: u16 = 30;
const MIN_RIGHT_WIDTH: u16 = 20;
const COLUMN_PADDING: u16 = 1;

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

/// 构造一条渠道行（协议留空，渲染不看它）。
fn channel(key: &str, name: &str, provider: &str, model_id: &str, enabled: bool) -> ChannelRow {
    ChannelRow {
        key: key.to_string(),
        profile_id: format!("{key}-profile"),
        name: name.to_string(),
        provider: provider.to_string(),
        protocol: String::new(),
        base_url: "https://api.example.com/v1".to_string(),
        api_key: "sk-test-key".to_string(),
        model_id: model_id.to_string(),
        user_agent: String::new(),
        enabled,
    }
}

/// 模型管理页的初始状态：两个渠道，当前模型是第一条。
fn model_management_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(
                vec![
                    channel("gpt-main", "主渠道", "openai", "gpt-5.2", true),
                    channel("claude-backup", "备用渠道", "anthropic", "claude-4", false),
                ],
                "gpt-main",
                channel("新渠道", "新渠道", "openai", "gpt-5.2", true),
            )
            .with_model("gpt-main"),
    )
}

/// 渲染一帧并返回终端缓冲。
fn draw(state: &SettingsState, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("测试终端");
    terminal
        .draw(|frame| omnicrawl_tui::ui::settings::render::render(frame, frame.area(), state))
        .expect("渲染设置面板");
    terminal.backend().buffer().clone()
}

/// 整屏文本（每行右去空白），用于内容断言。
///
/// `Paragraph` 把宽字符写进一格后按宽度前进，续格留空（未标记 `skip`），
/// 所以这里按显示宽度跳过续格，才能还原出可比的文本。
fn text(buffer: &Buffer) -> String {
    text_of(buffer, 0, buffer.area.width)
}

/// 只取 `[start, end)` 这几列的文本；用于把断言限定在某一栏。
fn text_of(buffer: &Buffer, start: u16, end: u16) -> String {
    let mut lines: Vec<String> = Vec::new();
    for y in 0..buffer.area.height {
        let mut line = String::new();
        let mut skip = 0usize;
        for x in start..end.min(buffer.area.width) {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let symbol = buffer[(x, y)].symbol();
            line.push_str(symbol);
            skip = unicode_width::UnicodeWidthStr::width(symbol).saturating_sub(1);
        }
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}

/// 找出某个字形首次出现的坐标。
fn find(buffer: &Buffer, glyph: &str) -> (u16, u16) {
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            if buffer[(x, y)].symbol() == glyph {
                return (x, y);
            }
        }
    }
    panic!("缓冲里没有字形 {glyph}");
}

#[test]
fn renders_both_columns_with_row_labels() {
    let buffer = draw(&state(), WIDTH, HEIGHT);
    let screen = text(&buffer);
    // 一级项只在左栏：右栏会把当前项的细节（如「当前模型渠道」）画出来，不能混进来比对。
    let left = text_of(&buffer, 0, LEFT_COLUMN_WIDTH);

    assert!(left.contains("模型管理"), "左栏第一项：{left}");
    assert!(left.contains("工具设置"), "左栏项：{left}");
    assert!(left.contains("沙盒"), "左栏最后一项：{left}");
    // 合并掉的三项不再作为一级项出现。
    assert!(!left.contains("模型渠道"), "旧「模型渠道」页已合并：{left}");
    assert!(!left.contains("推理强度"), "旧「推理强度」页已合并：{left}");
    assert!(
        !screen.contains("↑↓ 选择设置项（右侧实时预览）"),
        "底部帮助行已删除：{screen}"
    );
    assert!(screen.contains("模型管理"), "右侧标题显示当前项");
}

#[test]
fn crosshair_border_follows_focus() {
    let mut state = state();
    let list_focus = draw(&state, WIDTH, HEIGHT);
    // 焦点在左栏：准星四角落在左栏框上（左右各内缩 1 格）。
    let left_box_right = COLUMN_PADDING + (LEFT_COLUMN_WIDTH - COLUMN_PADDING * 2) - 1;
    assert_eq!(find(&list_focus, "⇘"), (COLUMN_PADDING, 0));
    assert_eq!(find(&list_focus, "⇙").0, left_box_right);
    assert_eq!(find(&list_focus, "⇗").0, COLUMN_PADDING);
    assert_eq!(find(&list_focus, "⇖").0, left_box_right);

    while state.selected_key() != "tools" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.focus(), Focus::Pane);
    let pane_focus = draw(&state, WIDTH, HEIGHT);
    // 焦点进右栏：左栏恢复圆角，准星移到右栏。
    assert_eq!(find(&pane_focus, "⇘").0, LEFT_COLUMN_WIDTH + COLUMN_PADDING);
    assert_eq!(
        find(&pane_focus, "⇖").0,
        WIDTH - COLUMN_PADDING - 1,
        "右栏框贴到终端右边"
    );
}

#[test]
fn model_management_panel_shows_channels_and_params() {
    let mut state = model_management_state();
    while state.selected_key() != "model_management" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::ModelManagement);
    let screen = text(&draw(&state, WIDTH, HEIGHT));

    assert!(screen.contains("主渠道"), "渠道列表：{screen}");
    assert!(screen.contains("[默认]"), "默认渠道要有标记：{screen}");
    assert!(screen.contains("模型与参数"), "分区标题：{screen}");
    assert!(screen.contains("当前模型渠道：主渠道"), "{screen}");
    assert!(screen.contains("上下文长度：128K"), "{screen}");
    assert!(screen.contains("上下文阈值：80%"), "{screen}");
    assert!(screen.contains("推理强度：关闭"), "{screen}");
    assert!(screen.contains("codex-auto-review：关闭"), "布尔开关默认关闭：{screen}");
    assert!(
        screen.contains("自动审查使用当前渠道的 codex-auto-review，默认关闭。"),
        "开关说明：{screen}"
    );
    assert!(screen.contains("N 新建"), "列表提示：{screen}");
}

#[test]
fn model_param_dropdown_overlay_lists_candidates_and_highlights_current() {
    let mut state = model_management_state();
    while state.selected_key() != "model_management" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 进入右栏
    for _ in 0..3 {
        state.handle_key(KeyCode::Down); // 渠道 2 条 → 分区行 → 「上下文长度」
    }
    state.handle_key(KeyCode::Enter); // 展开候选
    assert_eq!(
        state.dropdown().map(|dropdown| dropdown.field),
        Some(DropdownField::ModelParam(ModelParamRow::Window)),
    );

    let buffer = draw(&state, WIDTH, HEIGHT);
    let screen = text(&buffer);
    assert!(screen.contains("32K"), "候选项要列出来：{screen}");
    assert!(screen.contains("131.072K"));

    // 高亮项（当前值 128K）用琥珀底色。
    let highlighted = buffer
        .content
        .iter()
        .any(|cell| cell.style().bg == Some(Color::Yellow));
    assert!(highlighted, "展开的候选列表要有高亮项");
    state.handle_key(KeyCode::Up);
    state.handle_key(KeyCode::Up);
    state.handle_key(KeyCode::Up);
    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("2048K"), "末档应能滚动到：{screen}");
    assert!(screen.contains("1047.576K"), "精确百万档应可见：{screen}");
}

#[test]
fn esc_collapses_dropdown_then_returns_then_closes() {
    let mut state = model_management_state();
    while state.selected_key() != "model_management" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter); // 展开
    assert_eq!(
        state.handle_key(KeyCode::Esc),
        None,
        "展开态 Esc 只收起下拉"
    );
    assert!(state.dropdown().is_none());
    assert_eq!(state.focus(), Focus::Pane);
    assert_eq!(state.handle_key(KeyCode::Esc), None, "再按一次回左栏");
    assert_eq!(state.focus(), Focus::List);
    assert_eq!(
        state.handle_key(KeyCode::Esc),
        Some(SettingsEvent::Close),
        "左栏 Esc 退出设置"
    );
}

#[test]
fn tools_panel_lists_switch_states() {
    let mut state = state();
    while state.selected_key() != "tools" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    let screen = text(&draw(&state, WIDTH, HEIGHT));

    assert!(screen.contains("read：已启用"), "{screen}");
    assert!(screen.contains("powershell：已关闭"));
    assert!(
        screen.contains("tts_synthesize：已启用"),
        "工具行只画名称与开关状态：{screen}"
    );
    assert!(!screen.contains("未注册"), "工具行不再带括号说明：{screen}");
    assert!(screen.contains("↑↓ 选择  ←→/Enter/空格 切换或换档  Esc 返回"));
    assert!(
        screen.contains("工具调用审查：自动审查"),
        "首行是审查模式：{screen}"
    );
}

#[test]
fn status_line_reports_apply_result() {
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
        "read已关闭，已保存到 C:\\Users\\demo\\.OmniCrawl\\config.toml。".to_string(),
    );
    let screen = text(&draw(&state, WIDTH, HEIGHT));

    assert!(screen.contains("read：已关闭"));
    assert!(
        screen.contains("已保存到"),
        "状态行要报出保存结果：{screen}"
    );
}

#[test]
fn kernel_rejection_is_appended_without_rolling_back() {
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
        "read已关闭，已保存到 config.toml。".to_string(),
    );
    state.note_kernel_rejection(
        &SettingsChange::ToolSwitch {
            name: "read".to_string(),
            enabled: false,
        },
        "内核未接受即时更新（内核未持有模型配置。），将在下次会话生效。",
    );
    let screen = text(&draw(&state, WIDTH, HEIGHT));

    assert!(screen.contains("将在下次会话生效"));
    assert!(screen.contains("read：已关闭"), "值不回滚");
}

#[test]
fn narrow_terminal_shrinks_left_column_and_keeps_both_boxes() {
    let state = state();
    let width = 40u16;
    let buffer = draw(&state, width, HEIGHT);
    let expected_left = left_column_width(width, LEFT_COLUMN_WIDTH, 24, MIN_RIGHT_WIDTH);
    assert_eq!(
        expected_left, 24,
        "40 列时左栏收缩到最小宽度（右栏再窄也不把左栏压到 24 以下）"
    );

    // 两栏都还在：左栏准星在 1，右栏准星在收缩后的左栏右边。
    assert_eq!(find(&buffer, "⇘"), (COLUMN_PADDING, 0));
    assert_eq!(
        find(&buffer, "⇙").0,
        COLUMN_PADDING + (expected_left - COLUMN_PADDING * 2) - 1
    );
    let screen = text(&buffer);
    assert!(screen.contains("模型管理"));
    // 页面底部那行全局帮助已删除（用户要求）；提示改画在右侧面板的下边框上。
    assert!(!screen.contains("↑↓ 选择设置项"), "不应再有底部帮助行");
}

#[test]
fn model_management_page_renders_list_then_form() {
    let mut state = model_management_state();
    while state.selected_key() != "model_management" {
        state.handle_key(KeyCode::Down);
    }

    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Enter); // 编辑选中渠道
    let form = text(&draw(&state, WIDTH, HEIGHT));
    assert!(form.contains("渠道名称：主渠道"), "表单字段：{form}");
    assert!(form.contains("请求方式：openai"), "{form}");
    // 新增的 API Key 行：只给掩码，明文不进界面。
    assert!(
        form.contains("API Key：****…-key"),
        "密钥行应只显示掩码：{form}"
    );
    assert!(form.contains("模型 ID：gpt-5.2"), "{form}");
    assert!(form.contains("Ctrl+S 保存"), "表单提示：{form}");
}

/// 决策渠道行的构造：凭据留空（渲染只看 key/名称/服务/地址/模型/重试次数/开关）。
fn decision(key: &str, name: &str, model: &str, enabled: bool) -> DecisionRow {
    let mut row = DecisionRow::default();
    row.key = key.to_string();
    row.name = name.to_string();
    row.mode = "jev".to_string();
    row.base_url = "https://api.typesafe.ai".to_string();
    row.model = model.to_string();
    row.retry_count = omnicrawl_config::features::decision_model::DEFAULT_DECISION_RETRY_COUNT;
    row.enabled = enabled;
    row
}

/// 结构化决策模型页：列表 → 表单 → 候选，与渠道页同形且可独立设置渠道与模型。
#[test]
fn decision_models_page_renders_list_then_form() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_decision_models(
            vec![
                decision("jev-main", "Jev 主渠道", "jev-latest", true),
                decision("jev-pinned", "固定版本渠道", "jev-1.13.0", false),
            ],
            "jev-main",
            decision("新渠道", "新渠道", "jev-latest", true),
        ),
    );
    while state.selected_key() != "decision_models" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::DecisionModels);
    let list = text(&draw(&state, WIDTH, HEIGHT));
    assert!(list.contains("Jev 主渠道"), "决策渠道列表：{list}");
    assert!(list.contains("[默认]"), "默认决策渠道要有标记：{list}");
    assert!(list.contains("jev-latest"), "明细行给出模型：{list}");
    assert!(list.contains("N 新建"), "列表提示：{list}");

    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Enter); // 编辑选中渠道
    let form = text(&draw(&state, WIDTH, HEIGHT));
    assert!(form.contains("渠道名称：Jev 主渠道"), "表单字段：{form}");
    assert!(form.contains("请求方式：jev"), "{form}");
    assert!(
        form.contains("模型 ID：jev-latest"),
        "决策模型单独可配：{form}"
    );
    assert!(
        form.contains("失败重试次数：3"),
        "重试次数默认 3 且可改：{form}"
    );
    // 密钥只显示掩码，明文不进界面。
    assert!(
        form.contains("API Key：（未配置）"),
        "未配密钥时给出占位：{form}"
    );
    assert!(form.contains("Ctrl+S 保存"), "表单提示：{form}");
}

/// 决策渠道的「请求方式」候选（当前只有 Jev）：展开、移动、确认都写回草稿。
#[test]
fn decision_mode_dropdown_selects_the_service() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_decision_models(
            vec![decision("jev-main", "Jev 主渠道", "jev-latest", true)],
            "jev-main",
            decision("新渠道", "新渠道", "jev-latest", true),
        ),
    );
    while state.selected_key() != "decision_models" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Enter); // 编辑渠道
    state.handle_key(KeyCode::Down); // 移到「请求方式」
    state.handle_key(KeyCode::Enter); // 展开候选
    let expanded = text(&draw(&state, WIDTH, HEIGHT));
    assert!(expanded.contains("↑↓ 选择"), "展开态提示：{expanded}");
    state.handle_key(KeyCode::Enter); // 确认候选
    let collapsed = text(&draw(&state, WIDTH, HEIGHT));
    assert!(
        !collapsed.contains("↑↓ 选择"),
        "确认后收起候选：{collapsed}"
    );
}

/// 选到 Cloudflare Workers AI：Base URL 行让位给 Account ID（地址由账户号拼出，不让用户填）。
#[test]
fn decision_cloudflare_mode_swaps_base_url_for_account_id() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_decision_models(
            vec![decision("jev-main", "Jev 主渠道", "jev-latest", true)],
            "jev-main",
            decision("新渠道", "新渠道", "jev-latest", true),
        ),
    );
    while state.selected_key() != "decision_models" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Enter); // 编辑渠道
    let jev_form = text(&draw(&state, WIDTH, HEIGHT));
    assert!(jev_form.contains("Base URL"), "默认方式显示地址：{jev_form}");
    assert!(
        !jev_form.contains("Account ID"),
        "默认方式不显示账户号：{jev_form}"
    );

    state.handle_key(KeyCode::Down); // 移到「请求方式」
    state.handle_key(KeyCode::Enter); // 展开候选
    state.handle_key(KeyCode::Down); // 第二项 = chat_completions
    state.handle_key(KeyCode::Down); // 第三项 = cloudflare_workers_ai
    state.handle_key(KeyCode::Enter); // 确认候选
    let cloudflare = text(&draw(&state, WIDTH, HEIGHT));
    assert!(cloudflare.contains("请求方式：cloudflare_workers_ai"), "{cloudflare}");
    assert!(
        !cloudflare.contains("Base URL"),
        "Cloudflare 方式不显示 Base URL：{cloudflare}"
    );
    assert!(cloudflare.contains("Account ID"), "改为填账户号：{cloudflare}");
}

/// `N` 新建的草稿在 `Ctrl+S` 之前不进列表，`Esc` 直接丢弃。
#[test]
fn decision_new_channel_is_drafted_until_saved() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_decision_models(
            vec![decision("jev-main", "Jev 主渠道", "jev-latest", true)],
            "jev-main",
            decision("新渠道", "新渠道", "jev-latest", true),
        ),
    );
    while state.selected_key() != "decision_models" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Char('n'));
    let drafting = text(&draw(&state, WIDTH, HEIGHT));
    assert!(drafting.contains("新渠道"), "草稿表单应可编辑：{drafting}");
    state.handle_key(KeyCode::Esc);
    assert_eq!(state.decision_rows().len(), 1, "Esc 丢弃草稿，列表不变");

    // Ctrl+S 才写盘（这里只验证产出的变更事件）。
    state.handle_key(KeyCode::Char('n'));
    let event = state.handle_ctrl_key(KeyCode::Char('s'));
    match event {
        Some(SettingsEvent::Apply(SettingsChange::DecisionModels { rows, default_key })) => {
            assert_eq!(rows.len(), 2, "草稿这时才落进列表");
            assert_eq!(default_key, "jev-main", "默认渠道沿用原值");
        }
        other => panic!("应当产出决策模型变更：{other:?}"),
    }
}

/// 决策页的 `D` 删除至少保留一条。
#[test]
fn decision_page_keeps_at_least_one_channel() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_decision_models(
            vec![decision("jev-main", "Jev 主渠道", "jev-latest", true)],
            "jev-main",
            decision("新渠道", "新渠道", "jev-latest", true),
        ),
    );
    while state.selected_key() != "decision_models" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Char('d'));
    assert_eq!(state.decision_rows().len(), 1, "最后一条不允许删除");
    assert_eq!(state.status(), "至少要保留一个决策渠道。");
}

/// 决策页下方的功能开关分区：列表照旧，开关行画在渠道之后、可切换并产出变更。
#[test]
fn decision_page_renders_and_toggles_feature_switches() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_decision_models(
                vec![decision("jev-main", "Jev 主渠道", "jev-latest", true)],
                "jev-main",
                decision("新渠道", "新渠道", "jev-latest", true),
            )
            .with_decision_switches(vec![DecisionSwitchRow {
                key: "tool_call_review".to_string(),
                label: "工具调用审查使用决策模型".to_string(),
                enabled: false,
            }]),
    );
    while state.selected_key() != "decision_models" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::DecisionModels);
    let list = text(&draw(&state, WIDTH, HEIGHT));
    assert!(list.contains("功能开关"), "开关分区标题：{list}");
    assert!(
        list.contains("[ ] 工具调用审查使用决策模型"),
        "关闭态开关行：{list}"
    );

    // 行序：渠道 1 条（占 1 个行号）之后就是开关；↓ 落到开关行。
    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Down); // 移到功能开关
    let event = state.handle_key(KeyCode::Right);
    match event {
        Some(SettingsEvent::Apply(SettingsChange::DecisionSwitch { key, enabled })) => {
            assert_eq!(key, "tool_call_review");
            assert!(enabled, "←/→ 就地翻转开关");
        }
        other => panic!("应当产出决策开关变更：{other:?}"),
    }

    // 开关行上按 N/D 不改渠道列表。
    let rows_before = state.decision_rows().len();
    state.handle_key(KeyCode::Char('n'));
    assert_eq!(state.decision_rows().len(), rows_before, "N 只作用于渠道行");
}

/// 「模型 ID」自动检测出的候选列表：超出一屏时窗口跟着游标走，前后各留一行省略提示。
#[test]
fn channel_model_candidates_scroll_with_the_selection() {
    let mut state =
        SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_channels(
            vec![channel("gpt-main", "主渠道", "openai", "gpt-5.2", true)],
            "gpt-main",
            channel("新渠道", "新渠道", "openai", "gpt-5.2", true),
        ));
    while state.selected_key() != "model_management" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Enter); // 编辑渠道
    for _ in 0..5 {
        state.handle_key(KeyCode::Down); // 走到「模型 ID」字段
    }
    state.handle_key(KeyCode::Enter); // 请宿主检测；这里直接回填结果
    let models: Vec<String> = (1..=30).map(|index| format!("model-{index:02}")).collect();
    state.set_channel_models(models, String::new());

    let head = text(&draw(&state, WIDTH, HEIGHT));
    assert!(head.contains("model-01"), "窗口起点是最前面的候选：{head}");
    assert!(
        head.contains("... 后面 21 个"),
        "超出一屏时给出尾部条目数：{head}"
    );
    assert!(
        !head.contains("... 前面"),
        "游标还在第一项时不该有前省略行：{head}"
    );

    for _ in 0..10 {
        state.handle_key(KeyCode::Down);
    }
    let scrolled = text(&draw(&state, WIDTH, HEIGHT));
    assert!(
        scrolled.contains("model-11"),
        "游标走到第 11 项时该候选必须可见：{scrolled}"
    );
    assert!(
        scrolled.contains("... 前面 6 个"),
        "窗口跟着游标下移：{scrolled}"
    );
}

#[test]
fn very_short_terminal_still_renders() {
    let state = state();
    let buffer = draw(&state, 30, 8);
    let screen = text(&buffer);
    assert!(!screen.is_empty(), "极窄极矮也要出内容而不是 panic");
}

#[test]
fn model_management_reasoning_row_renders_candidate_overlay() {
    let mut state = model_management_state();
    while state.selected_key() != "model_management" {
        state.handle_key(KeyCode::Down);
    }
    let collapsed = text(&draw(&state, WIDTH, HEIGHT));
    assert!(
        collapsed.contains("推理强度：关闭"),
        "缺省档位 none 的文案：{collapsed}"
    );

    state.handle_key(KeyCode::Enter); // 进右侧面板
    for _ in 0..5 {
        state.handle_key(KeyCode::Down); // 渠道 2 条 + 三个参数行
    }
    assert!(state.model_param_rows()[3].2, "选中推理强度行");
    state.handle_key(KeyCode::Enter); // 展开候选
    let buffer = draw(&state, WIDTH, HEIGHT);
    let screen = text(&buffer);
    assert!(screen.contains("超高"), "候选项要列出来：{screen}");
    assert!(screen.contains("最大"));
    assert!(
        buffer
            .content
            .iter()
            .any(|cell| cell.style().bg == Some(Color::Yellow)),
        "展开的候选列表要有高亮项"
    );
}

#[test]
fn feature_page_status_line_reports_saved_path() {
    let mut state = state();
    while state.selected_key() != "memory" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::Memory);
    assert_eq!(state.memory_row_value(MemoryRow::Enabled), "已关闭", "缺省关闭");

    state.handle_key(KeyCode::Enter); // 进面板后第一行就是开关，直接翻面
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Feature {
            key: "memory".to_string(),
            enabled: true,
        }))
    );
    state.apply_succeeded(
        &SettingsChange::Feature {
            key: "memory".to_string(),
            enabled: true,
        },
        "记忆功能已开启，已保存到 config.toml。".to_string(),
    );

    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("记忆功能已开启"), "状态行：{screen}");
    assert!(screen.contains("开启"), "折叠框已翻到开启");
}

#[test]
fn worklog_page_renders_its_three_rows() {
    let mut state = state();
    while state.selected_key() != "worklog" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::Worklog);
    assert_eq!(state.worklog_row_value(WorklogRow::Enabled), "已开启", "缺省开启");

    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("工作日志"), "左栏与页内都要有这一项：{screen}");
    assert!(screen.contains("清除所有工作日志"), "缺一行：{screen}");
    assert!(screen.contains("打开工作日志文件夹"), "缺一行：{screen}");
    assert!(screen.contains("已开启"), "开关状态要显示出来");
}

/// 带表单初值的设置状态：顾问页（停用 / effort=high / 渠道+模型）与压缩页（启用）。
fn form_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(
                vec![
                    channel("gpt-main", "主渠道", "openai", "gpt-5.2", true),
                    channel("gpt-backup", "备用渠道", "anthropic", "claude-4", true),
                ],
                "gpt-main",
                channel("新渠道", "新渠道", "openai", "gpt-5.2", true),
            )
            .with_model("gpt-main")
            .with_form(
                FormKind::Advisor,
                vec![
                    FieldValue::Flag(false),
                    FieldValue::Text("high".to_string()),
                    FieldValue::Text("gpt-backup".to_string()),
                    FieldValue::Text("claude-4".to_string()),
                ],
            )
            .with_form(
                FormKind::ToolOutputCompression,
                vec![
                    FieldValue::Flag(true),
                    FieldValue::Flag(true),
                    FieldValue::Text("low".to_string()),
                    FieldValue::Text("1200".to_string()),
                    FieldValue::Text("24000".to_string()),
                    FieldValue::Text("1500".to_string()),
                    FieldValue::Text("60".to_string()),
                    FieldValue::Text("gpt-main".to_string()),
                    FieldValue::Text("gpt-5.2".to_string()),
                ],
            ),
    )
}

#[test]
fn advisor_page_renders_fields_and_candidate_overlay() {
    let mut state = form_state();
    while state.selected_key() != "advisor" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::Form(FormKind::Advisor));
    let collapsed = text(&draw(&state, WIDTH, HEIGHT));
    assert!(
        collapsed.contains("effort：高"),
        "字段与当前值：{collapsed}"
    );
    assert!(
        collapsed.contains("顾问渠道：备用渠道"),
        "渠道列显示渠道名：{collapsed}"
    );
    assert!(
        collapsed.contains("顾问模型：claude-4"),
        "模型列显示模型 ID：{collapsed}"
    );
    assert!(
        !collapsed.contains("该设置页尚未迁移到 Rust 宿主"),
        "顾问页已经迁移：{collapsed}"
    );

    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Down); // 移到 effort
    state.handle_key(KeyCode::Enter); // 展开候选
    let buffer = draw(&state, WIDTH, HEIGHT);
    let screen = text(&buffer);
    assert!(screen.contains("超高"), "候选项要列出来：{screen}");
    assert!(
        buffer
            .content
            .iter()
            .any(|cell| cell.style().bg == Some(Color::Yellow)),
        "展开的候选列表要有高亮项"
    );
}

#[test]
fn compression_page_renders_budgets_and_status() {
    let mut state = form_state();
    while state.selected_key() != "tool_output_compression" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::Form(FormKind::ToolOutputCompression));

    state.handle_key(KeyCode::Enter);
    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("最小压缩字符数：1200"), "{screen}");
    assert!(screen.contains("单条压缩超时（秒）：60"), "{screen}");
    assert!(
        screen.contains("压缩渠道：主渠道"),
        "渠道列显示渠道名：{screen}"
    );
    assert!(
        screen.contains("压缩模型：gpt-5.2"),
        "模型列显示模型 ID：{screen}"
    );
    assert!(screen.contains("Ctrl+S 保存"), "表单提示：{screen}");

    // 保存失败只在状态行留话，草稿原样保留（不静默改用户的输入）。
    state.apply_failed("设置未完成：压缩结果上限必须是正整数。".to_string());
    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("压缩结果上限必须是正整数"), "{screen}");
    assert!(
        screen.contains("最小压缩字符数：1200"),
        "失败不丢草稿：{screen}"
    );
}

#[test]
fn compression_page_renders_channel_and_model_dropdowns() {
    let mut state = form_state();
    while state.selected_key() != "tool_output_compression" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    // 走到「压缩渠道」并展开：候选是配置里的渠道。
    for _ in 0..7 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("备用渠道"), "渠道候选要列出来：{screen}");
    assert!(!screen.contains("渠道选择"), "双列选择器已移除：{screen}");

    // 「压缩模型」列展开：候选是当前渠道自带的模型 ID。
    state.handle_key(KeyCode::Esc);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("gpt-5.2"), "模型候选：{screen}");
}

#[test]
fn newly_migrated_form_pages_render_their_fields() {
    let mut state = form_state();
    for (key, label) in [
        ("desensitization", "屏蔽异常时中止"),
        ("run_guard", "重复率阈值（0～1）"),
        ("agent_workspace", "隔离模式"),
        ("image_gen", "默认尺寸"),
    ] {
        while state.selected_key() != key {
            state.handle_key(KeyCode::Down);
        }
        state.handle_key(KeyCode::Enter);
        let screen = text(&draw(&state, WIDTH, HEIGHT));
        assert!(screen.contains(label), "{key} 页要渲染出字段：{screen}");
        assert!(
            !screen.contains("该设置页尚未迁移到 Rust 宿主"),
            "{key} 页已经迁移：{screen}"
        );
        state.handle_key(KeyCode::Esc);
    }
}

#[test]
fn subagents_page_renders_sections_and_values() {
    let mut state = SettingsState::new(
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
                key: "max_concurrency".to_string(),
                label: "最大并发数".to_string(),
                value: "2".to_string(),
                toggle: false,
                active: false,
                section: "高级参数",
            },
        ]),
    );
    while state.selected_key() != "subagents" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::Subagents);
    state.handle_key(KeyCode::Enter);
    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("子任务功能"), "分区标题：{screen}");
    assert!(screen.contains("高级参数"), "{screen}");
    assert!(screen.contains("功能总开关：已关闭"), "{screen}");
    assert!(screen.contains("最大并发数：2"), "{screen}");
    assert!(screen.contains("Enter 修改") && screen.contains("←→ 换档"), "提示行：{screen}");
    assert!(
        !screen.contains("该设置页尚未迁移到 Rust 宿主"),
        "子任务页已经迁移：{screen}"
    );
}

#[test]
fn vision_page_renders_native_state_and_model_rows() {
    let mut state = SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_vision(
        true,
        vec![
            VisionModelRef::custom("gpt-main"),
            VisionModelRef::custom("gpt-backup"),
        ],
        Some(false),
    ));
    while state.selected_key() != "vision" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::Vision);
    state.handle_key(KeyCode::Enter);
    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("模型原生视觉：已关闭"), "{screen}");
    assert!(screen.contains("视觉代理：已启用"), "{screen}");
    assert!(screen.contains("[1] gpt-main"), "列表首项：{screen}");
    assert!(screen.contains("[2] gpt-backup"), "列表次项：{screen}");
    // 提示只画在下边框上：窄终端会截断尾部，断言可见的那一段即可。
    assert!(screen.contains("N 原生视觉"), "提示行：{screen}");
    assert!(state.pane_hint().contains("Ctrl+S 保存"), "提示含保存键");
    assert!(
        !screen.contains("该设置页尚未迁移到 Rust 宿主"),
        "视觉页已经迁移：{screen}"
    );
}

// ---------- 鼠标：点选与悬停 ----------

/// 右栏第 `index` 个可点行在屏幕上的行号。
///
/// 反查渲染时记下的命中区，而不是在测试里再算一遍面板内部的布局（标题行、缩进、
/// 窗口滚动都会有影响）。
fn pane_row_y(state: &SettingsState, index: usize) -> u16 {
    (0..HEIGHT)
        .find(|row| state.hit_at(40, *row) == Some(HitAction::PaneRow(index)))
        .unwrap_or_else(|| panic!("右栏第 {index} 行应当可点"))
}

/// 左栏第 `index` 个一级项所在的行号（同理反查）。
fn list_row_y(state: &SettingsState, index: usize) -> u16 {
    (0..HEIGHT)
        .find(|row| state.hit_at(5, *row) == Some(HitAction::Row(index)))
        .unwrap_or_else(|| panic!("左栏第 {index} 行应当可点"))
}

/// 该行是不是被悬停加亮。
///
/// 扫整行而不是看单格：中文标签占两列，其后一个「续格」的 `skip` 为真，刷新时会被
/// 跳过（它本来就被宽字形覆盖），逐格断言会误报。
/// 给定横向范围内的该行是否有黄色字体（悬停高亮：不再用下划线）。
///
/// 只看悬停区域那几列：右栏的选中项本来就是琥珀色，全行扫会把别人的黄也算进来。
fn row_is_hovered_yellow(state: &SettingsState, area: ratatui::layout::Rect) -> bool {
    let buffer = draw(state, WIDTH, HEIGHT);
    (area.x..area.x.saturating_add(area.width))
        .any(|x| buffer[(x, area.y)].style().fg == Some(Color::Yellow))
}

#[test]
fn left_column_click_switches_page_and_enters_the_pane() {
    let mut state = state();
    draw(&state, WIDTH, HEIGHT);
    let tools_index = omnicrawl_tui::ui::settings::ROW_ORDER
        .iter()
        .position(|key| *key == "tools")
        .expect("工具页在左栏");
    let y = list_row_y(&state, tools_index);
    let action = state.hit_at(5, y).expect("左栏行应当可点");
    assert!(state.click(action).is_none(), "切页不产出配置变更事件");
    assert_eq!(state.selected(), tools_index);
    assert_eq!(state.selected_key(), "tools");
    assert_eq!(state.pane(), Pane::Tools);
    assert_eq!(state.focus(), Focus::Pane, "点左栏等于 Enter，直接进右栏");
}

#[test]
fn pane_row_click_selects_first_and_activates_on_the_same_row() {
    let mut state = state();
    while state.selected_key() != "tools" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    draw(&state, WIDTH, HEIGHT);
    // 首行是审查模式，逐工具开关从第 2 行（下标 1）起。
    let y = pane_row_y(&state, 1);

    let action = state.hit_at(40, y).expect("工具行应当可点");
    assert!(
        state.click(action).is_none(),
        "首次点击只把选中移到该行，不能顺手把开关翻掉"
    );
    assert_eq!(state.tool_selected(), 1);

    let event = state.click(action).expect("再点当前行等同 Enter");
    assert!(
        matches!(event, SettingsEvent::Apply(_)),
        "工具开关行确认后应当产出配置变更事件"
    );
}

#[test]
fn web_search_left_row_opens_its_own_page() {
    let mut state = state();
    draw(&state, WIDTH, HEIGHT);
    let index = omnicrawl_tui::ui::settings::ROW_ORDER
        .iter()
        .position(|key| *key == "web_search")
        .expect("联网搜索在左栏");
    let y = list_row_y(&state, index);

    let action = state.hit_at(5, y).expect("左栏行应当可点");
    assert!(state.click(action).is_none(), "切页不产出配置变更事件");
    assert_eq!(state.selected_key(), "web_search");
    assert_eq!(state.pane(), Pane::Form(FormKind::WebSearch));
    assert_eq!(state.focus(), Focus::Pane, "点左栏等于 Enter，直接进右栏");
}

#[test]
fn approval_row_is_the_first_clickable_row_and_cycles() {
    let mut state = state();
    while state.selected_key() != "tools" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    // 进入面板时首行（审查模式）已被选中；往下挪一行（到第一个工具开关）才能观察到
    // 「首次点击只移动」。
    state.handle_key(KeyCode::Down);
    assert_eq!(state.tool_selected(), 1);
    draw(&state, WIDTH, HEIGHT);

    let y = pane_row_y(&state, 0);
    let action = state.hit_at(40, y).expect("审查模式行应当可点");
    assert!(state.click(action).is_none(), "首次点击只移动选中");
    assert_eq!(state.tool_selected(), 0);

    let event = state.click(action).expect("再点当前行等同 Enter");
    assert!(
        matches!(
            event,
            SettingsEvent::Apply(SettingsChange::ToolApproval { .. })
        ),
        "审查模式行确认后应当产出审批变更事件，实际：{event:?}"
    );
}

#[test]
fn dropdown_option_click_confirms_the_choice() {
    let mut state = model_management_state();
    while state.selected_key() != "model_management" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    for _ in 0..3 {
        state.handle_key(KeyCode::Down); // 渠道 2 条 → 分区行 → 「上下文长度」
    }
    state.handle_key(KeyCode::Enter); // 展开候选
    let options = state.dropdown_options();
    assert!(!options.is_empty(), "上下文长度行应当有候选");
    let index = options.iter().position(|(label, _)| label == "272K").expect("272K 候选");
    while state.dropdown().expect("候选已展开").selected != index {
        state.handle_key(KeyCode::Down);
    }
    draw(&state, WIDTH, HEIGHT);

    // 浮层画在面板之上：同一个落点应当先命中候选行。
    let (column, row) = (
        40u16,
        (0..HEIGHT as usize)
            .map(|row| row as u16)
            .find(|row| state.hit_at(40, *row) == Some(HitAction::Option(index)))
            .expect("272K 候选应当可点"),
    );
    let action = state.hit_at(column, row).expect("浮层候选可点");
    let event = state.click(action).expect("选候选并确认");
    match event {
        SettingsEvent::Apply(SettingsChange::ContextWindow { tokens }) => {
            assert_eq!(tokens, 272_000, "应保留所选精确 Token 数")
        }
        other => panic!("应当产出上下文长度变更：{other:?}"),
    }
}

#[test]
fn hover_paints_the_row_under_the_cursor_yellow() {
    let mut state = state();
    draw(&state, WIDTH, HEIGHT);
    assert!(state.hover_area().is_none(), "未悬停时没有加亮行");

    let y = list_row_y(&state, 2);
    let action = state.hit_at(5, y).expect("左栏行应当可点");
    state.set_hover(Some(action));
    let area = state.hover_area().expect("悬停行应当有区域");
    assert_eq!(area.y, y);
    assert!(row_is_hovered_yellow(&state, area), "悬停行应当是黄色字体");
    let above = ratatui::layout::Rect { y: y - 1, ..area };
    let below = ratatui::layout::Rect { y: y + 1, ..area };
    assert!(!row_is_hovered_yellow(&state, above), "上一行不该加亮");
    assert!(!row_is_hovered_yellow(&state, below), "下一行不该加亮");

    state.set_hover(None);
    assert!(
        !row_is_hovered_yellow(&state, area),
        "光标移开后加亮应当消失"
    );
}

/// 展开的候选浮层是整块盖在内容之上：被它覆盖的字段行不得从候选右侧透出来。
///
/// 曾经的 bug：浮层只画边框与候选文字，浮层范围内的其余格子保留着下面那几行字段的
/// 残留（「Exa API Key：（未配置）」与高亮候选挤在同一行）。
#[test]
fn expanded_dropdown_overlay_covers_the_rows_beneath_it() {
    let mut state = state();
    while state.selected_key() != "web_search" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 进联网搜索页
    let collapsed = text(&draw(&state, WIDTH, HEIGHT));
    assert!(
        collapsed.contains("Tavily API Key：（未配置）"),
        "收起态能看到凭据字段：{collapsed}"
    );
    assert!(collapsed.contains("Exa API Key：（未配置）"), "{collapsed}");
    assert!(
        collapsed.contains("Firecrawl API Key：（未配置）"),
        "{collapsed}"
    );
    assert!(
        collapsed.contains("AnySearch API Key：（未配置）"),
        "{collapsed}"
    );
    assert!(
        collapsed.contains("TinyFish API Key：（未配置）"),
        "{collapsed}"
    );

    state.handle_key(KeyCode::Enter); // 展开「搜索引擎」候选
    let buffer = draw(&state, WIDTH, HEIGHT);
    let screen = text(&buffer);
    assert!(screen.contains("duckduckgo"), "候选项要列出来：{screen}");
    assert!(
        !screen.contains("API Key"),
        "被浮层盖住的字段行不能透出来：{screen}"
    );

    // 高亮那一行只有候选本身，没有底下的残留。
    let row = (0..HEIGHT)
        .find(|y| state.hit_at(40, *y) == Some(HitAction::Option(0)))
        .expect("浮层首项应当可点");
    let lines: Vec<String> = screen.lines().map(str::to_string).collect();
    let line = &lines[row as usize];
    assert!(line.contains("duckduckgo"), "高亮行是候选本身：{line}");
    assert!(!line.contains("API Key"), "高亮行不许有残留：{line}");

    // 候选比浮层高时靠滚动看全：末项是负载均衡，游标走到最后也要能画出来。
    let labels: Vec<String> = state
        .dropdown_options()
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    assert!(
        labels.iter().any(|label| label == "mixed"),
        "综合搜索也要在候选里：{labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "负载均衡"),
        "负载均衡也要在候选里：{labels:?}"
    );
    for _ in 1..labels.len() {
        state.handle_key(KeyCode::Down);
    }
    let tail = text(&draw(&state, WIDTH, HEIGHT));
    assert!(
        tail.contains("负载均衡"),
        "游标移到最后一项时它必须可见：{tail}"
    );

    // 收起后字段行原样回来（Clear 只擦浮层那一块）。
    state.handle_key(KeyCode::Esc);
    let collapsed = text(&draw(&state, WIDTH, HEIGHT));
    assert!(
        collapsed.contains("Exa API Key：（未配置）"),
        "收起后字段行要恢复：{collapsed}"
    );
}

/// 键位提示只画一次（下边框上）：状态行不再重复同一段文案。
#[test]
fn pane_hint_is_not_repeated_in_the_status_line() {
    for key in [
        "tools",
        "mcp",
        "subagents",
        "vision",
        "model_management",
        "decision_models",
        "embedding_models",
        "tts",
    ] {
        let mut state = state();
        while state.selected_key() != key {
            state.handle_key(KeyCode::Down);
        }
        assert_eq!(state.status(), "", "{key} 页初始不该有状态文本");
        let right = text_of(&draw(&state, WIDTH, HEIGHT), LEFT_COLUMN_WIDTH, WIDTH);
        let hinted = right
            .lines()
            .filter(|row| row.contains('↑') && row.contains('↓'))
            .count();
        assert_eq!(
            hinted, 1,
            "「{key}」页的键位提示出现了 {hinted} 次：\n{right}"
        );
    }
}

/// 键位提示必须画在右侧面板的**下边框**上（用户要求）：同一行既有提示文字又有 '─'，
/// 而且不再占框内单独一行。
#[test]
fn pane_hint_sits_on_the_bottom_border() {
    let mut state = state();
    // 走到「工具设置」页：单选类面板本来就没有提示行，这里要挑有的。
    while state.selected_key() != "tools" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.focus(), omnicrawl_tui::ui::settings::Focus::Pane);
    let buffer = draw(&state, WIDTH, HEIGHT);
    let hint = state.pane_hint();
    assert!(!hint.is_empty(), "进入面板后应当有键位提示");

    let line = state.pane_hint();
    let marker = line
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string();
    assert!(
        marker.starts_with('↑') || marker.contains('↑'),
        "提示以方向键开头：{line}"
    );
    let border_row = text(&buffer)
        .lines()
        .find(|row| row.contains(&marker) && row.contains('─'))
        .map(|row| row.to_string());
    assert!(
        border_row.is_some(),
        "提示应当在下边框那一行：{hint:?}\n{}",
        text(&buffer)
    );
}

/// 菜单行用 sRGB 纯白：ANSI `white` 会被部分终端渲染成灰阶（只有加粗才变亮白）。
#[test]
fn menu_rows_use_white_text() {
    let buffer = draw(&state(), WIDTH, HEIGHT);
    let rows: Vec<String> = text_of(&buffer, 0, LEFT_COLUMN_WIDTH)
        .lines()
        .map(str::to_string)
        .collect();
    let mut checked = 0;
    for (y, row) in rows.iter().enumerate() {
        if !row.contains("工具设置") {
            continue;
        }
        for x in 0..LEFT_COLUMN_WIDTH {
            let cell = &buffer[(x, y as u16)];
            // 只检查正文：边框与空白不参与菜单配色（焦点框本身是琥珀色）。
            if cell.symbol().trim().is_empty() || matches!(cell.symbol(), "│" | "─") {
                continue;
            }
            assert_eq!(
                cell.style().fg,
                Some(Color::Rgb(255, 255, 255)),
                "菜单行应为纯白：{row}"
            );
        }
        checked += 1;
    }
    assert_eq!(checked, 1, "应当找到一行「工具设置」");
}

/// 沙盒页要真的画出来：一级项在左栏、右侧是 13 行字段。
///
/// 字段多于一屏能显示的宽度不测（纵向滚动是既有表单页的公共逻辑），
/// 这里只保证「页能打开、行数对、标签对」，防止加了一级项却没接渲染。
#[test]
fn sandbox_page_renders_its_fields() {
    let mut state = state();
    state.select_key("sandbox");
    let buffer = draw(&state, WIDTH, HEIGHT);

    let left = text_of(&buffer, 0, LEFT_COLUMN_WIDTH);
    assert!(left.contains("沙盒"), "左栏应有一级项「沙盒」");
    assert_eq!(state.pane(), Pane::Form(FormKind::Sandbox));

    // 12 个字段要同时在右侧可见：字段表与渲染共用同一份 `specs()`，漏接会在这里暴露。
    let buffer = draw(&state, WIDTH, HEIGHT);
    let right = text_of(&buffer, LEFT_COLUMN_WIDTH, WIDTH);
    for label in [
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
    ] {
        assert!(
            right.contains(label),
            "沙盒页缺少字段「{label}」：\n{right}"
        );
    }
    assert!(
        !right.contains("沙盒外自动审查"),
        "已移除的沙盒外自动审查不应再出现在沙盒设置页：\n{right}"
    );
}


#[test]
fn skills_management_renders_resident_selector_and_mouse_options() {
    let mut state = SettingsState::new(SettingsValues::new(128_000, 80, vec![])
        .with_suggestion(false, vec![omnicrawl_tui::ui::settings::SuggestionSkillRow {
            name: "sample-skill".to_string(),
            scope: "user".to_string(),
            description: "Sample description".to_string(),
        }]));
    state.select_key("suggestion");
    let buffer = draw(&state, WIDTH, HEIGHT);
    let screen = text(&buffer);
    assert!(screen.contains("skills管理"));
    assert!(screen.contains("建议模型：跟随主模型"));
    assert!(screen.contains("常驻 Skill：无"));
    assert!(screen.contains("sample-skill"));
    let mut resident_hit = None;
    for y in 0..HEIGHT {
        for x in LEFT_COLUMN_WIDTH..WIDTH {
            if state.hit_at(x, y) == Some(HitAction::PaneRow(2)) {
                resident_hit = Some((x, y));
                break;
            }
        }
    }
    let (x, y) = resident_hit.expect("常驻行的鼠标命中区");
    state.click(state.hit_at(x, y).unwrap());
    state.click(HitAction::PaneRow(2));
    assert_eq!(state.dropdown().unwrap().field, DropdownField::ResidentSkill);
    let buffer = draw(&state, WIDTH, HEIGHT);
    let overlay = text(&buffer);
    assert!(overlay.contains("[ ] sample-skill"), "候选带勾选标记：{overlay}");
    assert_eq!(state.click(HitAction::Option(1)), Some(SettingsEvent::Apply(
        SettingsChange::ResidentSkills { names: vec!["sample-skill".to_string()] }
    )));
    // 常驻是多选：点完浮层还在，勾选状态跟着写盘结果回填。
    assert_eq!(state.dropdown().unwrap().field, DropdownField::ResidentSkill);
    assert!(state.resident_skill_names().is_empty());
}

/// 「后台活跃」是左栏的第二项，且能单独进它自己的页。
#[test]
fn background_page_is_the_second_left_row() {
    let mut state = state();
    draw(&state, WIDTH, HEIGHT);
    assert_eq!(
        omnicrawl_tui::ui::settings::ROW_ORDER[1],
        "background",
        "后台活跃排在第二位"
    );
    let left = text_of(&draw(&state, WIDTH, HEIGHT), 0, LEFT_COLUMN_WIDTH);
    assert!(left.contains("后台活跃"), "左栏第二项：{left}");

    let index = omnicrawl_tui::ui::settings::ROW_ORDER
        .iter()
        .position(|key| *key == "background")
        .expect("后台活跃在左栏");
    let y = list_row_y(&state, index);
    let action = state.hit_at(5, y).expect("左栏行应当可点");
    assert!(state.click(action).is_none(), "切页不产出配置变更事件");
    assert_eq!(state.selected_key(), "background");
    assert_eq!(state.pane(), Pane::Background);
}

/// 后台活跃页把两个开关都画出来，值是「标签：已关闭」。
#[test]
fn background_page_renders_both_switches() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_background(BackgroundValues {
            resident: false,
            autostart: false,
            running: false,
            supported: true,
        }),
    );
    state.select_key("background");
    let screen = text(&draw(&state, WIDTH, HEIGHT));
    assert!(screen.contains("常驻后台"), "{screen}");
    assert!(screen.contains("开机自启动"), "{screen}");
    assert!(screen.contains("已关闭"), "默认两项都关闭：{screen}");
}

/// TTS 页「服务商 provider」行与普通选择项同为 sRGB 纯白（不能是会被终端画灰的 ANSI white），
/// 且页内不再出现额外的「保存」按钮行。
#[test]
fn tts_provider_row_uses_normal_selectable_color_without_extra_save_row() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    state.select_key("tts");
    state.handle_key(KeyCode::Enter);
    let buffer = draw(&state, WIDTH, HEIGHT);
    let right = text_of(&buffer, LEFT_COLUMN_WIDTH, WIDTH);
    assert!(
        !right.lines().any(|line| line.trim_start().starts_with("保存")),
        "TTS 页不应再有额外保存行：{right}"
    );
    let mut checked = 0;
    for (y, line) in text_of(&buffer, LEFT_COLUMN_WIDTH, WIDTH)
        .lines()
        .enumerate()
    {
        if !line.contains("服务商 provider") && !line.contains("模型 model") {
            continue;
        }
        for x in LEFT_COLUMN_WIDTH..WIDTH {
            let cell = &buffer[(x, y as u16)];
            if cell.symbol().trim().is_empty() || matches!(cell.symbol(), "│" | "─" | "›") {
                continue;
            }
            assert_eq!(
                cell.style().fg,
                Some(Color::Rgb(255, 255, 255)),
                "服务商行应与普通选择项同色（纯白）：{line}"
            );
        }
        checked += 1;
    }
    assert!(checked >= 2, "服务商与模型两行都应当被检查");
}
