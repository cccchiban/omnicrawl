//! 渲染冒烟：把界面画进 `TestBackend`，检查 HUD、消息流、面板与输入框真的出现在屏幕上。
//!
//! 这里不动终端也不起内核，只驱动 `ui::render` 与状态机。

use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::Terminal;
use unicode_width::UnicodeWidthStr;

use omnicrawl_core::{ToolCall, ToolResult};
use omnicrawl_ipc::bridge::{HostEvent, TextPayload, ToolEventPayload, ToolStartedPayload};
use omnicrawl_ipc::Id;
use omnicrawl_tui::args::ApprovalMode;
use omnicrawl_tui::host::{ASK_USER_TOOL, TODO_TOOL};
use omnicrawl_tui::state::{AppState, Record};
use omnicrawl_tui::ui;
use omnicrawl_tui::ui::fullscreen::rendering::welcome_logo::BadgeLink;

/// 渲染一帧并返回可见文本行。
///
/// 宽字符（CJK）只在自己的格里写 symbol，后面那格是占位空格；拼行时要跳过占位格，
/// 否则中文会被空格拆开。
fn screen(state: &AppState, width: u16, height: u16) -> Vec<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("测试终端应当可用");
    terminal
        .draw(|frame| ui::render(frame, state, None))
        .expect("渲染不应失败");
    let buffer = terminal.backend().buffer();
    let row_width = buffer.area.width as usize;
    buffer
        .content
        .chunks(row_width)
        .map(|row| {
            let mut line = String::new();
            let mut skip = 0usize;
            for cell in row {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let symbol = cell.symbol();
                line.push_str(symbol);
                skip = UnicodeWidthStr::width(symbol).saturating_sub(1);
            }
            line
        })
        .collect()
}

fn tool_call(name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        name: name.to_string(),
        arguments: arguments.as_object().cloned().unwrap_or_default(),
        id: "c1".to_string(),
        function_name: name.to_string(),
    }
}

fn chatting_state() -> AppState {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.telemetry.context_window = Some(1_000_000);
    let now = Instant::now();
    state.begin_turn(
        "t1".to_string(),
        "你好，帮我看看".to_string(),
        Vec::new(),
        Vec::new(),
    );
    state.apply(
        &HostEvent::ReasoningDelta(TextPayload {
            text: "先读文件".to_string(),
        }),
        now,
    );
    state.apply(
        &HostEvent::ToolStarted(ToolStartedPayload {
            step: 1,
            call: tool_call("bash", serde_json::json!({"command": "pytest -q"})),
        }),
        now,
    );
    state.apply(
        &HostEvent::ToolFinished(ToolEventPayload {
            call: tool_call("bash", serde_json::json!({"command": "pytest -q"})),
            result: ToolResult {
                ok: true,
                output: "12 passed".to_string(),
                full_output: String::new(),
                error_code: None,
                retryable: false,
            },
        }),
        now + Duration::from_millis(800),
    );
    state.apply(
        &HostEvent::Delta(TextPayload {
            text: "测试通过。".to_string(),
        }),
        now,
    );
    state.start_batch(
        Id::Number(1),
        vec![tool_call(
            TODO_TOOL,
            serde_json::json!({"todos": [
                {"id": "1", "step": "写骨架", "completed": true},
                {"id": "2", "step": "接审批", "completed": false}
            ]}),
        )],
    );
    state.status = Some("正在调用".to_string());
    // 底部 HUD 由宿主每帧重建；测试直接调一次，拿到最新遥测行。
    state.refresh_hud();
    state
}

#[test]
fn status_line_follows_retry_and_streaming() {
    // 用户报的场景：模型重试一次之后，输入框上的状态显示不再自动刷新。
    // 两条都要成立——重试提示当场刷上去，模型重新出内容后再让位回运行态。
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    let now = Instant::now();
    state.begin_turn(
        "t1".to_string(),
        "问问看".to_string(),
        Vec::new(),
        Vec::new(),
    );

    let status_top = |lines: &[String]| {
        lines
            .iter()
            .position(|line| {
                line.starts_with('─')
                    && (line.contains("正在重试") || line.contains("正在调用"))
            })
            .unwrap_or_else(|| panic!("应有一行带上边框状态的横线：{lines:?}"))
    };
    state.apply(
        &HostEvent::RetryStatus(omnicrawl_ipc::bridge::MessagePayload {
            message: "正在重试(第1次)".to_string(),
        }),
        now,
    );
    let lines = screen(&state, 80, 14);
    assert!(
        lines[status_top(&lines)].contains("正在重试(第1次)"),
        "重试提示要立刻画到状态行上：{lines:?}"
    );

    state.apply(
        &HostEvent::Delta(TextPayload {
            text: "答复".into(),
        }),
        now,
    );
    let lines = screen(&state, 80, 14);
    assert!(
        lines[status_top(&lines)].contains("正在调用"),
        "模型重新出内容后状态行要让位回运行态：{lines:?}"
    );
    assert!(
        !lines.join("\n").contains("正在重试"),
        "旧提示不该留在任何一块上：{lines:?}"
    );
}

#[test]
fn input_group_uses_thin_top_bottom_lines_and_the_status_sits_on_the_top_line() {
    // 任务清单 / 排队预览 / 提示 / 命令菜单 / 输入本体共用**组上下两条细横线**，
    // 无左右竖线、无圆角；运行状态（`⠋ 正在调用 [ ESC ]`）嵌在上横线上。
    let state = chatting_state();
    let lines = screen(&state, 80, 14);
    let top = lines
        .iter()
        .position(|line| line.contains("正在调用"))
        .unwrap_or_else(|| panic!("状态应当出现在上横线上：{lines:?}"));
    assert!(
        lines[top].starts_with('─') && lines[top].ends_with('─'),
        "状态行就是输入区的上横线（细线，无圆角）：{:?}",
        lines[top]
    );
    assert!(
        lines[top].contains("[ ESC ]"),
        "运行中仍带 ESC 提示：{:?}",
        lines[top]
    );
    // 会话流里不再有状态行：状态只出现这一次（上横线上那次）。
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("正在调用"))
            .count(),
        1,
        "状态只应出现在上横线上：{lines:?}"
    );
    // 下横线是一条纯 `─` 横线，没有圆角或左右竖线。
    assert!(
        lines
            .iter()
            .any(|line| !line.is_empty() && line.chars().all(|ch| ch == '─')),
        "应当有纯细线的下横线：{lines:?}"
    );
}

#[test]
fn bottom_hud_conversation_todos_and_composer_are_on_screen() {
    let state = chatting_state();
    let lines = screen(&state, 110, 24);
    let text = lines.join("\n");

    // 底部单行 HUD：贴齐屏幕底缘，内容是遥测 + 工作区（不再轮播）。
    let hud = lines.last().expect("应有一行底部 HUD");
    assert!(hud.contains("0/1M 0%"), "底栏应带上下文占用：{hud:?}");
    let progress = hud.split_once("0/1M 0%").unwrap().0.trim();
    assert_eq!(progress.width(), 15);
    assert!(progress.chars().all(|ch| ('⠀'..='⣿').contains(&ch)));
    assert!(progress.ends_with('⡱'));
    assert!(hud.contains("t/s"), "底栏应带速率段：{hud:?}");
    assert!(hud.contains("omnicrawl"), "底栏应带工作区名：{hud:?}");
    assert!(
        !hud.contains("stub-model"),
        "模型改到欢迎 Logo 下的会话徽标：{hud:?}"
    );
    assert!(!hud.contains('│'), "底栏改用 ⁕ 分隔：{hud:?}");
    assert!(
        !lines[0].contains("stub-model"),
        "顶部不再有 HUD：{:?}",
        lines[0]
    );

    assert!(text.contains("◆ 你好，帮我看看"), "缺少用户消息：{text}");
    assert!(text.contains("◇ 测试通过。"), "缺少正文：{text}");
    assert!(text.contains("思考"), "缺少思考段：{text}");
    assert!(text.contains("bash"), "缺少工具卡：{text}");
    assert!(text.contains("✓ 成功"), "工具卡应显示成功状态：{text}");
    assert!(text.contains("▣ 写骨架"), "缺少已完成项：{text}");
    assert!(text.contains("▢ 接审批"), "缺少未完成项：{text}");
    assert!(
        text.contains("› 输入消息或 / 命令"),
        "缺少输入框占位：{text}"
    );
    assert!(text.contains("正在调用"), "缺少状态行：{text}");
}

#[test]
fn bottom_hud_shows_model_health_after_version_and_keeps_it_when_narrow() {
    for (health, badge, expected_color) in [
        (0u8, "● 正常", ratatui::style::Color::Green),
        (1, "● 偏移", ratatui::style::Color::Yellow),
        (2, "● 降智", ratatui::style::Color::Red),
    ] {
        let mut state = chatting_state();
        state.telemetry.model_health = health;
        state.refresh_hud();
        let lines = screen(&state, 110, 24);
        let hud = lines.last().expect("应有一行底部 HUD");
        let expected = format!("{} {badge}", state.version);
        assert!(
            hud.contains(&expected),
            "状态 {health} 底栏应在版本号右侧显示检测状态：{hud:?}"
        );
        // 版本号与检测状态之间只隔一个空格，紧挨在右边。
        assert!(
            !hud.contains(&format!("{}  {badge}", state.version)),
            "版本号与检测状态不该被拉开：{hud:?}"
        );

        // 实心圆点真的用主题色画到了单元格上。
        let backend = TestBackend::new(110, 24);
        let mut terminal = Terminal::new(backend).expect("测试终端应当可用");
        terminal
            .draw(|frame| ui::render(frame, &state, None))
            .expect("渲染不应失败");
        let buffer = terminal.backend().buffer();
        let row = buffer.area.height as usize - 1;
        let dot = buffer
            .content
            .chunks(buffer.area.width as usize)
            .nth(row)
            .expect("底栏行")
            .iter()
            .find(|cell| cell.symbol() == "●")
            .expect("底栏应画出实心圆点");
        assert_eq!(dot.fg, expected_color, "状态 {health} 圆点颜色不对");
    }

    // 窄终端：左侧遥测与工作区让位，版本号与检测状态仍完整保留在底栏末尾。
    let state = chatting_state();
    let version = state.version.clone();
    let lines = screen(&state, 40, 16);
    let hud = lines.last().expect("应有一行底部 HUD");
    assert!(
        hud.contains(&format!("{version} ● 正常")),
        "窄终端应优先保留版本与检测状态：{hud:?}"
    );
    assert!(hud.width() <= 40, "窄终端底栏不应超宽：{hud:?}");
}

#[test]
fn approval_panel_and_question_panel_take_over_bottom_area() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.start_batch(
        Id::Number(2),
        vec![tool_call(
            "bash",
            serde_json::json!({"command": "pytest -q"}),
        )],
    );
    let text = screen(&state, 100, 20).join("\n");
    assert!(text.contains("工具审批"), "缺少审批面板：{text}");
    assert!(text.contains("bash"), "审批面板应显示工具名：{text}");
    assert!(text.contains("确认执行"), "缺少确认执行选项：{text}");
    assert!(
        text.contains("确认执行，并且不再过问"),
        "缺少不再过问选项：{text}"
    );
    assert!(text.contains("▸ 确认执行"), "默认应选中确认执行：{text}");
    assert!(text.contains("取消"), "缺少取消选项：{text}");

    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.start_batch(
        Id::Number(3),
        vec![tool_call(
            ASK_USER_TOOL,
            serde_json::json!({
                "question": "选哪个方案？",
                "kind": "select",
                "options": ["先补工具层", "先补设置面板"]
            }),
        )],
    );
    let terminal_text = screen(&state, 100, 20).join("\n");
    assert!(
        terminal_text.contains("当前问题"),
        "缺少提问面板：{terminal_text}"
    );
    assert!(terminal_text.contains("选哪个方案？"), "{terminal_text}");
    assert!(
        terminal_text.contains("▸ 先补工具层"),
        "应标出当前选择：{terminal_text}"
    );
    assert!(terminal_text.contains("先补设置面板"), "{terminal_text}");
}

#[test]
fn block_cursor_sits_in_the_composer() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.composer.insert("输入中");
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("测试终端应当可用");
    terminal
        .draw(|frame| ui::render(frame, &state, None))
        .expect("渲染不应失败");
    // 光标是自绘的绿色粗块（不再设终端光标）：
    // 提示符 `› ` 占最左两列，正文紧跟在它后面——三个全角字的 6 列排在第 2..8 列，光标落在第 8 列。
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(0, 9)].symbol(), "›", "输入中提示符也要在最左侧");
    assert_eq!(buffer[(1, 9)].symbol(), " ", "提示符后空一格再接正文");
    assert_eq!(buffer[(2, 9)].symbol(), "输", "正文应排在提示符 `› ` 之后");
    let cell = &buffer[(8, 9)];
    assert_eq!(
        cell.style().bg,
        Some(ratatui::style::Color::LightGreen),
        "光标格应是绿色粗块：{:?}",
        cell.style()
    );
    assert_eq!(
        terminal.backend().cursor_position().y,
        0,
        "不再让终端自己画光标"
    );
}

#[test]
fn empty_composer_caret_sits_after_the_prompt_arrow() {
    let state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("测试终端应当可用");
    terminal
        .draw(|frame| ui::render(frame, &state, None))
        .expect("渲染不应失败");
    let buffer = terminal.backend().buffer();
    // 提示符 `› ` 占两列：箭头本身保持蓝色，绿色光标块落在它后面那一格（第 2 列）。
    let arrow = &buffer[(0, 9)];
    assert_eq!(
        arrow.symbol(),
        "›",
        "箭头不能被光标盖住：{:?}",
        arrow.symbol()
    );
    assert_ne!(
        arrow.style().bg,
        Some(ratatui::style::Color::LightGreen),
        "光标不能画在箭头上"
    );
    let cell = &buffer[(2, 9)];
    assert_eq!(
        cell.style().bg,
        Some(ratatui::style::Color::LightGreen),
        "空输入时光标应停在 `› ` 之后：{:?}",
        cell.style()
    );
    assert_eq!(
        state.composer_caret(),
        Some(ratatui::layout::Position::new(2, 9)),
        "插入点登记也要在箭头之后"
    );
}

#[test]
fn composer_caret_blinks_and_redraws_on_phase_change() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    // 相位起点是构造时刻（`reset_caret_blink` 也取实时钟），测试从「现在」之后推时间。
    let start = Instant::now();
    state.reset_caret_blink();
    let before = state.refresh_versions().composer;
    assert!(!state.tick_caret_blink(start + Duration::from_millis(100)));
    assert!(state.caret_blink_visible(), "周期内保持可见");
    assert_eq!(state.refresh_versions().composer, before, "未切换不置脏");

    assert!(state.tick_caret_blink(start + Duration::from_millis(600)));
    assert!(!state.caret_blink_visible(), "半周期后应隐藏");
    assert!(state.refresh_versions().composer > before, "切换要请求重绘");

    // 隐藏相位下渲染不出绿色块，但插入点仍登记（输入法落点不变）。
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("测试终端应当可用");
    terminal
        .draw(|frame| ui::render(frame, &state, None))
        .expect("渲染不应失败");
    let buffer = terminal.backend().buffer();
    assert_ne!(
        buffer[(2, 9)].style().bg,
        Some(ratatui::style::Color::LightGreen),
        "隐藏相位不应画光标块"
    );
    assert_eq!(state.composer_caret(), Some(ratatui::layout::Position::new(2, 9)));

    // 再过一个半周期回到可见，渲染重新出现绿色块。
    assert!(state.tick_caret_blink(start + Duration::from_millis(1100)));
    assert!(state.caret_blink_visible(), "一周期后应重新可见");
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("测试终端应当可用");
    terminal
        .draw(|frame| ui::render(frame, &state, None))
        .expect("渲染不应失败");
    assert_eq!(
        terminal.backend().buffer()[(2, 9)].style().bg,
        Some(ratatui::style::Color::LightGreen)
    );
}

/// 输入法的候选窗跟前摄文本跟的是**终端光标**：它必须落在输入框插入点上。
///
/// 用户的症状是「页面一刷新焦点就不在输入栏、打字时文字跳来跳去」——光标块是自绘的，
/// 终端光标全程隐藏又从不挪位，于是停在最后一处写屏位置（会话区末尾），输入法就把前摄
/// 文字画到那里去了。
#[test]
fn terminal_cursor_follows_the_composer_caret() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.composer.insert("输入中");
    let _terminal = draw(&mut state, 80, 12);
    let caret = state.composer_caret().expect("输入框在屏上时应有插入点");
    // 提示符 `› ` 占最左两列，3 个全角字的正文从第 2 列起、占 6 列，插入点在第 8 列。
    assert_eq!(
        caret,
        ratatui::layout::Position::new(8, 9),
        "插入点应是自绘粗块那一格"
    );

    // 设置面板铺满整屏时主输入框不在屏上：插入点登记清掉，不能把光标留在被盖住的位置。
    let settings = omnicrawl_tui::ui::settings::SettingsState::new(
        omnicrawl_tui::ui::settings::SettingsValues::new(128_000, 80, Vec::new()),
    );
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("测试终端应当可用");
    terminal
        .draw(|frame| ui::render(frame, &state, Some(&settings)))
        .expect("渲染不应失败");
    assert_eq!(
        state.composer_caret(),
        None,
        "设置面板下没有主输入框的插入点"
    );
}

/// 渲染一帧（只画，不取文本）。
fn draw(state: &AppState, width: u16, height: u16) -> Terminal<TestBackend> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("测试终端应当可用");
    terminal
        .draw(|frame| ui::render(frame, state, None))
        .expect("渲染不应失败");
    terminal
}

#[test]
fn long_composer_input_shows_a_scrollbar() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    for index in 1..=8 {
        state.composer.insert(&format!("第{index}行"));
        state.composer.newline();
    }
    let lines = screen(&state, 80, 16);
    let bar = lines.iter().filter(|line| line.contains('█')).count();
    assert!(bar > 0, "输入超长时右侧要有细线滚动条：{lines:?}");
}

#[test]
fn queued_message_wraps_to_the_composer_width() {
    // 用户报告：排队预览里的长消息不换行，只被截成一行。
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.begin_turn("t1".to_string(), "先跑一轮".to_string(), Vec::new(), Vec::new());
    let long = "这是一条很长的排队消息，用来确认预览条会按栏宽折行".repeat(3);
    state.queue_pending(long.clone(), Vec::new(), Vec::new());

    let width = 60u16;
    let lines = screen(&state, width, 20);
    let body: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("1. ") || line.contains("排队消息"))
        .collect();
    assert!(
        body.len() >= 2,
        "排队消息应当折成多行而不是一行截断：{lines:?}"
    );
    // 折出的每一行都不越过方框右缘，且除末行外都排满栏宽。
    for line in &body {
        assert!(
            UnicodeWidthStr::width(line.as_str()) <= width as usize,
            "排队行不能超宽：{line:?}"
        );
    }
    assert!(
        !lines.join("\n").contains("…条"),
        "不该用省略号截断内容：{lines:?}"
    );
}

#[test]
fn queued_message_wrap_keeps_the_whole_message_reachable() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.begin_turn("t1".to_string(), "先跑一轮".to_string(), Vec::new(), Vec::new());
    state.queue_pending("短消息".to_string(), Vec::new(), Vec::new());
    let lines = screen(&state, 60, 18);
    let text = lines.join("\n");
    assert!(text.contains("⏳ 1 条消息排队"), "缺少标题行：{text}");
    assert!(text.contains("1. 短消息"), "短消息照常一行显示：{text}");
    assert!(text.contains("[ DELETE ]"), "行尾撤回热区仍在：{text}");
}

#[test]
fn history_scroll_hides_the_newest_lines() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    for index in 1..=20 {
        state.begin_turn(
            format!("t{index}"),
            format!("第{index}条消息"),
            Vec::new(),
            Vec::new(),
        );
    }
    state.begin_turn(
        "t21".to_string(),
        "最后一条".to_string(),
        Vec::new(),
        Vec::new(),
    );
    let bottom = screen(&state, 80, 14).join("\n");
    assert!(bottom.contains("最后一条"), "默认应跟随最新：{bottom}");
    assert!(
        !bottom.contains("第1条消息"),
        "窗口应只显示最新部分：{bottom}"
    );

    state.scroll_by(-999);
    let top = screen(&state, 80, 14).join("\n");
    assert!(
        top.contains("██████"),
        "上翻到顶先看到欢迎块（Logo 随显示流滚动、可回看）：{top}"
    );
    assert!(
        !top.contains("最后一条"),
        "上翻后不该再跟最新：{top}"
    );
    // 越过欢迎块（宽 80 时 4 行留白 + 8 行 Logo）就能看到最早的消息。
    let viewport = ratatui::layout::Rect::new(0, 0, 80, 14);
    let area = ui::layout(viewport, &state).conversation;
    let text = ui::conversation::text_area(area);
    let total = ui::conversation::display_line_count(&state, text.width);
    let offset_to_first = total - usize::from(text.height) - 12;
    state.scroll_to_bottom();
    state.scroll_by(-(offset_to_first as isize));
    let scrolled = screen(&state, 80, 14).join("\n");
    assert!(
        scrolled.contains("第1条消息"),
        "欢迎块之后是最早的消息：{scrolled}"
    );
    assert!(
        !scrolled.contains("最后一条"),
        "上翻后不该再跟最新：{scrolled}"
    );
    state.scroll_to_bottom();
    assert!(
        screen(&state, 80, 14).join("\n").contains("最后一条"),
        "回到底部应重新跟随最新"
    );
    // 记录本身没有被滚动丢掉。
    assert_eq!(
        state
            .records
            .iter()
            .filter(|record| matches!(record, Record::User(_)))
            .count(),
        21
    );
}

#[test]
fn command_menu_renders_directly_above_the_composer() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state
        .composer
        .set_commands(omnicrawl_tui::commands::command_options());
    // 屏幕上一行菜单：候选来自统一命令源，选中项带 `› ` 与描述段。
    // 用 `/sett` 而不是 `/se`：后者同时是 `/sessions` 的前缀，会有两行候选。
    state.composer.insert("/sett");
    let lines = screen(&state, 80, 12);
    let menu_row = lines
        .iter()
        .position(|line| line.contains("· 打开中文设置面板"))
        .unwrap_or_else(|| panic!("菜单项应当出现在屏幕上：{lines:?}"));
    // 菜单行在输入区组内，没有左边框，选中标记紧贴左缘。
    assert!(
        lines[menu_row].starts_with("› /settings"),
        "唯一候选即选中项：{:?}",
        lines[menu_row]
    );
    // 菜单**在输入区上下横线之间**（对映 Python `#composer-wrap`：菜单与输入共用一个组），
    // 所以它下面一行直接就是框内的输入文本行，再下面一行才是下横线。
    let composer_row = menu_row + 1;
    assert!(
        lines[composer_row + 1].starts_with('─'),
        "输入行下面应当是细线下横线：{:?}",
        lines[composer_row + 1]
    );

    assert!(
        lines[composer_row].contains("/sett"),
        "输入卡内容行应带输入文本：{:?}",
        lines[composer_row]
    );
}

/// 1x1 红点 PNG（与 `image_preview` / `conversation` 单测用的是同一样本）。
const PNG_1X1: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

/// 界面上一张 read_image 卡片：走真实的附件登记入口，等后台解码落定。
fn read_image_state() -> AppState {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.telemetry.context_window = Some(1_000_000);
    let now = Instant::now();
    state.begin_turn(
        "t1".to_string(),
        "看看这张图".to_string(),
        Vec::new(),
        Vec::new(),
    );
    let call = tool_call(
        "read_image",
        serde_json::json!({"path": "shot.png", "prompt": "描述"}),
    );
    state.apply(
        &HostEvent::ToolStarted(ToolStartedPayload {
            step: 1,
            call: call.clone(),
        }),
        now,
    );
    state.apply(
        &HostEvent::ToolFinished(ToolEventPayload {
            call: call.clone(),
            result: ToolResult {
                ok: true,
                output: "{\"path\":\"shot.png\",\"media_type\":\"image/png\",\"bytes\":12}"
                    .to_string(),
                full_output: String::new(),
                error_code: None,
                retryable: false,
            },
        }),
        now + Duration::from_millis(300),
    );
    // 宿主从批次附件里登记；这里用同一条入口，走的也是同一条解码链路。
    state.register_tool_images(
        "c1",
        &[omnicrawl_controllers::types::ToolImageAttachment {
            media_type: "image/png".to_string(),
            data_base64: PNG_1X1.to_string(),
            filename: "shot.png".to_string(),
            detail: "auto".to_string(),
        }],
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if state.tick_image_previews() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    state
}

#[test]
fn a_read_image_card_paints_the_thumbnail_and_drops_the_json_payload() {
    let state = read_image_state();
    // 占位块占了几行：图片至少要把这些格子涂上颜色。
    let rows = omnicrawl_tui::ui::conversation::display_lines(&state, 78)
        .iter()
        .filter(|line| line.image.is_some())
        .count();
    assert!(rows > 0, "read_image 的卡片应当铺出图片占位行");

    let backend = TestBackend::new(80, 30);
    let mut terminal = Terminal::new(backend).expect("测试终端");
    terminal
        .draw(|frame| ui::render(frame, &state, None))
        .expect("渲染不应失败");
    let buffer = terminal.backend().buffer();
    // 半块字形把图片写成字符格的前/背景色（纯色图的字符本身是空格），因此判据是
    // 「这些格子拿到了非默认的 Rgb 色」——没有图片时占位行是一片默认色。
    let painted = buffer
        .content
        .iter()
        .filter(|cell| {
            matches!(cell.fg, ratatui::style::Color::Rgb(..))
                || matches!(cell.bg, ratatui::style::Color::Rgb(..))
        })
        .count();
    assert!(
        painted >= rows,
        "缩略图应当画进 {rows} 行占位格，实得 {painted} 个着色格"
    );

    let text = screen(&state, 80, 30).join(
        "
",
    );
    assert!(
        !text.contains("media_type"),
        "read_image 的 JSON 载荷应当让位给图片：{text}"
    );
    assert!(
        !text.contains("正在准备图片"),
        "解码完成后不该还停在提示行：{text}"
    );
}

#[test]
fn an_image_tool_without_attachments_keeps_its_payload() {
    // 附件没到（模型没看图、工具没执行）时按普通卡片渲染，不会先空出一块。
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.telemetry.context_window = Some(1_000_000);
    let now = Instant::now();
    state.begin_turn(
        "t1".to_string(),
        "看看这张图".to_string(),
        Vec::new(),
        Vec::new(),
    );
    let call = tool_call(
        "read_image",
        serde_json::json!({"path": "shot.png", "prompt": "描述"}),
    );
    state.apply(
        &HostEvent::ToolStarted(ToolStartedPayload { step: 1, call }),
        now,
    );
    let text = screen(&state, 80, 30).join(
        "
",
    );
    assert!(!text.contains("正在准备图片"), "{text}");
    assert!(text.contains("read_image"), "{text}");
}

#[test]
fn subagent_window_page_matches_the_main_agent_layout() {
    // 子代理窗口复用主代理那套页面：会话区（过程文本 + 工具卡）、输入区方框、
    // 底部 HUD 都要出现，状态行里写的是批次与任务进度。
    let mut state = AppState::new("子代理".to_string(), String::new(), ApprovalMode::Auto);
    state.subagent_text("先看一眼仓库结构".to_string());
    state.subagent_tool_started(
        "c1".to_string(),
        "read".to_string(),
        serde_json::json!({"path": "src/lib.rs"}),
    );
    state.subagent_tool_completed("c1", true, "pub mod ui;", Some(0.12));
    state.set_subagent_running(true);
    state.set_status(Some("子代理 · batch-1 · 0/1".to_string()));

    let lines = screen(&state, 80, 24);
    let text = lines.join("\n");
    // 会话区：过程文本与工具卡（与主代理同一套渲染，卡片默认折叠只显标题行）。
    assert!(text.contains("先看一眼仓库结构"), "{text}");
    assert!(text.contains("read src/lib.rs"), "{text}");
    assert!(text.contains("✓ 成功"), "{text}");
    // 输入区上下细横线：没有圆角，占位文案与状态行都在。
    let thin_lines = lines.iter().filter(|line| line.starts_with('─')).count();
    assert!(thin_lines >= 2, "缺少输入区上下横线：{text}");
    assert!(text.contains("输入消息或"), "缺少占位文案：{text}");
    // 状态行写在上横线上。
    assert!(text.contains("子代理 · batch-1"), "{text}");
}

#[test]
fn welcome_logo_shows_the_session_badge_beneath_it() {
    // 空会话首屏：块字播完后，下方那行徽标要带着当前模型与开关出现。
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "deepseek-4.1-flash".to_string(),
        ApprovalMode::Review,
    );
    state.mcp_servers = 1;
    let badge = omnicrawl_tui::ui::fullscreen::rendering::welcome_logo::session_badge_text(
        &state.model,
        "high",
        state.approval.label(),
        state.mcp_servers as i64,
    );
    state.logo.set_subtitle(badge);

    let text = screen(&state, 120, 30).join("\n");
    assert!(
        text.contains("deepseek-4.1-flash * THINKING HIGH APPROVAL REV MCP 1"),
        "欢迎页应当在块字下方显示会话徽标：{text}"
    );

    // 四段可点区都登记上了（模型名 / 推理档 / 审批模式 / MCP 数量）：同一行、从左到右。
    let areas = state.welcome_badge_areas();
    assert!(areas.iter().all(Option::is_some), "四段都应可点：{areas:?}");
    let row = areas[0].expect("模型名可点").y;
    assert!(
        areas.iter().all(|area| area.expect("可点区").y == row),
        "四段在同一行：{areas:?}"
    );
    assert!(
        areas
            .windows(2)
            .all(|pair| pair[0].expect("左段").x < pair[1].expect("右段").x),
        "四段从左到右排列：{areas:?}"
    );

    // 落点换算成跳转目标：模型名与推理档 → 模型管理，审批模式 → 工具设置，MCP 数 → MCP 设置。
    let link_at = |slot: usize| {
        let area = areas[slot].expect("可点区");
        state.welcome_badge_link_at(area.x, area.y)
    };
    assert_eq!(link_at(0), Some(BadgeLink::ModelManagement));
    assert_eq!(link_at(1), Some(BadgeLink::ModelManagement));
    assert_eq!(link_at(2), Some(BadgeLink::Tools));
    assert_eq!(link_at(3), Some(BadgeLink::Mcp));
    assert_eq!(
        state.welcome_badge_link_at(0, 0),
        None,
        "徽标之外不触发跳转"
    );
}

#[test]
fn assistant_markdown_links_are_written_as_osc8_hyperlinks() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
    state.apply(
        &HostEvent::Delta(TextPayload {
            text: "查看 [GitHub Actions 完整运行记录](https://example.com/actions)\n".to_string(),
        }),
        Instant::now(),
    );
    let terminal = draw(&state, 80, 30);
    let buffer = terminal.backend().buffer();
    let symbols: Vec<&str> = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(
        symbols
            .iter()
            .any(|symbol| symbol.contains("\x1b]8;;https://example.com/actions\x1b\\")),
        "链接起始格应带 OSC 8 目标：{symbols:?}"
    );
    assert!(
        symbols.iter().any(|symbol| symbol.contains("\x1b]8;;\x1b\\")),
        "链接末格应关闭 OSC 8：{symbols:?}"
    );
    let joined: String = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .filter(|symbol| *symbol != " ")
        .collect();
    assert!(
        joined.contains("查看") && joined.contains("完整运行记录"),
        "链接文字仍须正常显示：{joined:?}"
    );
    assert!(
        joined.contains("GitHub") && joined.contains("Actions"),
        "链接文字应完整拼出：{joined:?}"
    );
}

#[test]
fn assistant_markdown_links_survive_wrapping_and_wide_characters() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
    state.apply(
        &HostEvent::Delta(TextPayload {
            text: "[这是一个很长的中文链接文字用来测试折行](https://example.com/wrapped)\n"
                .to_string(),
        }),
        Instant::now(),
    );
    let terminal = draw(&state, 24, 30);
    let buffer = terminal.backend().buffer();
    let symbols: Vec<&str> = buffer.content.iter().map(|cell| cell.symbol()).collect();
    let opens = symbols
        .iter()
        .filter(|symbol| symbol.contains("\x1b]8;;https://example.com/wrapped\x1b\\"))
        .count();
    let closes = symbols
        .iter()
        .filter(|symbol| symbol.contains("\x1b]8;;\x1b\\"))
        .count();
    assert!(opens >= 2, "折成多行的链接每行都要重新开始 OSC 8：{symbols:?}");
    assert_eq!(opens, closes, "每个 OSC 8 起始都要有结束：{symbols:?}");
}

#[test]
fn multiple_markdown_links_on_one_row_get_their_own_targets() {
    let mut state = AppState::new(
        "omnicrawl".to_string(),
        "stub-model".to_string(),
        ApprovalMode::Manual,
    );
    state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
    state.apply(
        &HostEvent::Delta(TextPayload {
            text: "先看 [记录](https://example.com/actions) 再看 [提交](https://example.com/commit)\n"
                .to_string(),
        }),
        Instant::now(),
    );
    let terminal = draw(&state, 100, 30);
    let buffer = terminal.backend().buffer();
    let symbols: Vec<&str> = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(
        symbols
            .iter()
            .any(|symbol| symbol.contains("\x1b]8;;https://example.com/actions\x1b\\")),
        "第一条链接应带自己的目标：{symbols:?}"
    );
    assert!(
        symbols
            .iter()
            .any(|symbol| symbol.contains("\x1b]8;;https://example.com/commit\x1b\\")),
        "同一行第二条链接也要能写入：{symbols:?}"
    );
}
