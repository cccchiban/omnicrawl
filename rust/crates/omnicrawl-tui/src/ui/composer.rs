//! 输入区：一整组（任务清单 / 排队预览 / 瞬时提示 / 命令菜单 / 输入本体）共用**一个**方框，
//! 对映 Python `#composer-wrap`——它把 TodoPlan、pending-queue、command-menu 与 TextArea 全
//! 装在同一个方框里，而不是让这些区间裸在屏幕上。
//!
//! 版式：方框本体只画「上横线 + 组内各行 + 输入行 + 下横线」两条细灰横线（无左右竖线、
//! 无四角圆角），对映截图的「无边框细线」样式。运行状态（`⠋ 正在调用 [ ESC ]`）画在
//! 方框**上横线**上（左侧嵌入：`─ ⠋ 正在调用 [ ESC ]────`），不再作为会话流里的一行。
//! **输入内容排在提示符 `› ` 之后**（提示符固定占左侧两列，输入中与空输入都在）。
//! 空输入时提示符后面显示占位文案 `输入消息或 / 命令`：提示符用强调蓝色，
//! 其余文字保持灰色 DIM；输入中则整个输入行左侧留出同样宽度的提示符列，
//! 正文（含软折行、光标、鼠标点选）从提示符右边那一列开始排。
//!
//! 内容超过 5 行（[`COMPOSER_MAX_LINES`]）时框内随光标滚动，右侧画一条与消息区同款的
//! 细线滚动条；鼠标滚轮落在正文上则按行翻看窗口（`Composer::scroll_rows`），此时插入点
//! 可能落在窗口之外，那一帧不画粗光标。光标由我们自己画成绿色粗块（`█` 风格的反白格），
//! 按 [`crate::state::CARET_BLINK_INTERVAL`] 闪烁，空输入时停在占位提示符 `› ` 之后。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use ratatui::Frame;

use super::fullscreen::terminal::theme;
use crate::state::{AppState, ComposerRow, COMPOSER_MAX_LINES};

/// 输入提示符：固定画在输入区最左侧（输入中与空输入都在），正文排在它后面。
/// 单独染成蓝色强调（对映截图里的蓝 `›`）。
const PROMPT: &str = "› ";
/// 提示符占用的显示列数（`›` 一格 + 空格一格）。
const PROMPT_WIDTH: u16 = 2;
/// 占位正文：保持灰色 DIM。
const PLACEHOLDER_TEXT: &str = "输入消息或 / 命令";
/// 上下横线各占的行数（没有左右边框列，只扣上下两行）。
const BORDER: u16 = 1;
/// 右侧留给细线滚动条的列数。
const SCROLLBAR_WIDTH: u16 = 1;

/// 输入本体占用的行数：框内换行行数（下限 1 行，上限 [`COMPOSER_MAX_LINES`]）。
///
/// 参数是**框内可用宽度**（方框内侧宽度），不含方框与组内其它区间——那是 [`group_height`] 的事。
pub fn height(state: &AppState, inner_width: u16) -> u16 {
    let body = body_width(inner_width);
    let (lines, _) = state.composer.visible_lines(body);
    (lines.len().max(1) as u16).min(COMPOSER_MAX_LINES as u16)
}

/// 输入区整组占用的行数：上下横线 + 任务清单 + 排队预览 + 瞬时提示 + 命令菜单 + 输入本体。
///
/// 组内各区间的行数沿用它们自己的计算（`panels::todo_height` / `queue::height` /
/// `notice_line_height` / [`menu_height`]），所以布局与各自渲染永远一致。
pub fn group_height(state: &AppState, outer_width: u16) -> u16 {
    let inner = inner_width(outer_width);
    2 * BORDER
        + super::panels::todo_height(state)
        + super::queue::height(state, inner)
        + super::notice_line_height(state)
        + menu_height(state)
        + height(state, inner)
}

/// 方框内侧宽度：没有左右竖线，整组宽度就是可用的内侧宽度。
pub fn inner_width(outer_width: u16) -> u16 {
    outer_width
}

/// 方框内部区域（只扣掉上下两条横线占用的两行）：组内各区间都排在这里面。
pub fn box_inner(area: Rect) -> Rect {
    Rect {
        x: area.x,
        y: area.y.saturating_add(BORDER),
        width: area.width,
        height: area.height.saturating_sub(2 * BORDER),
    }
}

/// 正文可用列宽：框内宽度扣掉左侧提示符列与右侧滚动条列（没有左右边框列，不再重复扣）。
pub fn body_width(inner_width: u16) -> u16 {
    inner_width
        .saturating_sub(SCROLLBAR_WIDTH + PROMPT_WIDTH)
        .max(1)
}

/// 输入框正文的矩形：框内输入区扣掉左侧 `› ` 提示符列和右侧那一列滚动条。
///
/// 渲染、光标坐标与鼠标命中（点一下定位插入点、拖选）共用它：几处各算一遍就会错开列，
/// 变成一个「看到的行」与「点到的是哪一格」对不上的动画。
pub fn text_rect(area: Rect) -> Rect {
    let gutter = PROMPT_WIDTH.min(area.width);
    Rect {
        x: area.x.saturating_add(gutter),
        width: area.width.saturating_sub(gutter + SCROLLBAR_WIDTH),
        ..area
    }
}

/// 画左侧提示符 `› `：占输入区最左两列、只画第一行；后续折行行留空对齐正文。
fn render_prompt(frame: &mut Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let gutter = Rect {
        x: area.x,
        y: area.y,
        width: PROMPT_WIDTH.min(area.width),
        height: 1,
    };
    let prompt = Line::from(Span::styled(PROMPT, theme::rich_style(theme::ACCENT_BLUE)));
    frame.render_widget(Paragraph::new(prompt), gutter);
}

/// 输入框上方菜单占用的行数：`/sessions` 会话菜单、`/model` 模型菜单优先，其次才是命令菜单。
///
/// 几套菜单不会同时打开（打开其一会被宿主收起其它菜单），每项一行，超出可见上限时
/// 随选择位滚动（对映 `_resize_composer_to_text` 的
/// `menu_rows = min(len(matches), COMMAND_MENU_VISIBLE_OPTIONS)`）。
pub fn menu_height(state: &AppState) -> u16 {
    if state.sessions_menu.is_open() {
        state.sessions_menu.visible_rows() as u16
    } else if state.model_menu.is_open() {
        state.model_menu.visible_rows() as u16
    } else {
        state.composer.menu().visible_rows() as u16
    }
}

/// 渲染输入框上方的菜单：`/sessions` 会话列表、`/model` 模型列表优先，否则是斜杠命令菜单。
///
/// 选中项 `› ` + 琥珀色，其余次级色，描述段弱化；菜单行与 Python 一样不软折行
/// （超宽部分裁断，对应 Textual 的 `no_wrap` + `ellipsis`）。
pub fn render_menu(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let rendered = if state.sessions_menu.is_open() {
        state.sessions_menu.render()
    } else if state.model_menu.is_open() {
        state.model_menu.render()
    } else {
        state.composer.menu().render()
    };
    let lines: Vec<Line<'static>> = rendered
        .split_lines()
        .iter()
        .map(|line| Line::from(line.to_spans()))
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// 画输入区方框：只画上下两条细灰横线（无左右竖线、无圆角），运行状态嵌在上横线上。
///
/// 状态行从最左一格 `─` 之后开始写（状态行自身还带一格右移，视觉上是
/// `─ ⠋ 正在调用 [ ESC ]────`）；其余没被状态占用的格子保持横线。
pub fn render_box(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height < 2 * BORDER || area.width == 0 {
        state.set_runtime_esc_area(None);
        return;
    }
    let border_style = theme::rich_style(theme::BORDER_MUTED);
    let bottom_y = area.bottom().saturating_sub(1);
    let buffer = frame.buffer_mut();
    for x in area.left()..area.right() {
        let top = &mut buffer[(x, area.y)];
        top.set_symbol("─");
        top.set_style(border_style);
        let bottom = &mut buffer[(x, bottom_y)];
        bottom.set_symbol("─");
        bottom.set_style(border_style);
    }
    // 状态行从 `─` 后一格开始写，留最左一格横线作视觉起点。
    let status_x = area.x.saturating_add(1);
    let status =
        super::conversation::runtime_status(state, usize::from(area.width.saturating_sub(1)));
    let esc = if let Some(status) = &status {
        let mut x = status_x;
        let right = area.right();
        for span in &status.spans {
            if x >= right {
                break;
            }
            let remaining = usize::from(right - x);
            let (next_x, _) =
                buffer.set_stringn(x, area.y, span.content.as_ref(), remaining, span.style);
            x = next_x;
        }
        // 记下 `[ ESC ]` 的屏幕矩形：鼠标悬停转淡黄、点击等价于按键盘 Esc。
        status.esc.and_then(|(offset, width)| {
            let x = status_x.saturating_add(offset);
            let width = width.min(area.right().saturating_sub(x));
            (width > 0).then_some(Rect {
                x,
                y: area.y,
                width,
                height: 1,
            })
        })
    } else {
        None
    };
    state.set_runtime_esc_area(esc);
}

/// 渲染输入本体：框内正文（空输入时是占位文案）+ 滚动条 + 粗光标。
///
/// 方框由 [`render_box`] 单独画（整组一个框），这里只写框内那几行。
pub fn render(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height == 0 || area.width == 0 {
        state.set_composer_caret(None);
        return;
    }
    // `area` 已经是方框**内部**的输入区（由 `ui::layout` 从方框里切出来），
    // 没有左右边框列；左侧两列固定留给提示符 `› `，正文从它右边开始排。
    let body = body_width(area.width);
    let (rows, cursor_row, start, total) = state.composer.visible_rows(body);
    let text = text_rect(area);
    if text.width == 0 {
        state.set_composer_caret(None);
        return;
    }
    render_prompt(frame, area);
    render_scrollbar(frame, area, total, text.height as usize, start);

    if state.composer.is_empty() {
        // 占位文案：提示符 `› ` 单独画在左侧（[`render_prompt`]），正文保持灰色 DIM；
        // 光标照样画（空白时也看得到插入点，与 TextArea 的占位行为一致），
        // 落在正文区第 0 列，即提示符 `› ` 之后。
        let placeholder = Line::from(Span::styled(
            PLACEHOLDER_TEXT,
            theme::rich_style(theme::TEXT_MUTED).add_modifier(Modifier::DIM),
        ));
        frame.render_widget(Paragraph::new(placeholder), text);
        if state.caret_blink_visible() {
            paint_block_cursor(frame.buffer_mut(), text, "", 0, 0);
        }
        state.set_composer_caret(caret_position(text, 0, 0));
        return;
    }

    let selection = state.composer.selection();
    let rendered: Vec<Line<'static>> = rows.iter().map(|row| styled_row(row, selection)).collect();
    frame.render_widget(Paragraph::new(rendered), text);

    // 滚轮把窗口翻到看不见插入点的地方时不画光标，也不登记终端光标：
    // 光标停在框内某一行反而是假的（那一行并不是插入点所在）。
    let Some(cursor_row) = cursor_row else {
        state.set_composer_caret(None);
        return;
    };
    let (_, column) = state.composer.cursor_position(body);
    let cursor_line = rows
        .get(cursor_row)
        .map(|row| row.text.as_str())
        .unwrap_or_default();
    if state.caret_blink_visible() {
        paint_block_cursor(
            frame.buffer_mut(),
            text,
            cursor_line,
            cursor_row as u16,
            column,
        );
    }
    state.set_composer_caret(caret_position(text, cursor_row as u16, column));
}

/// 插入点的屏幕坐标：正文区起点 + （行, 列）；落在正文区之外时返回 `None`。
///
/// 列到达正文宽度（插入点在本行最后一个字符之后）时按终端语义落到下一行行首。
/// 事件循环每帧把隐藏的终端光标挪到这里：输入法的候选窗跟前摄文本跟的是终端光标，
/// 停在别处就会「打字时前摄文字飘在会话区末尾」。
fn caret_position(text: Rect, row: u16, column: usize) -> Option<ratatui::layout::Position> {
    let width = usize::from(text.width);
    if width == 0 || text.height == 0 {
        return None;
    }
    let row = usize::from(row) + column / width;
    let x = text.x.checked_add(u16::try_from(column % width).ok()?)?;
    let y = text.y.checked_add(u16::try_from(row).ok()?)?;
    let inside = x < text.right() && y < text.bottom();
    inside.then_some(ratatui::layout::Position::new(x, y))
}

/// 把一行拆成「未选中 / 选中 / 未选中」三段；选中段反白（与消息区拖选同一套观感）。
///
/// 选区按**全文字符区间**给，行里存的是自己在全文里的区间（`[start, end)`），所以先求交
/// 再换算到行内下标：直接用行长度累加会在换行符处错一格。
fn styled_row(row: &ComposerRow, selection: Option<(usize, usize)>) -> Line<'static> {
    let Some((start, end)) = selection else {
        return Line::raw(row.text.clone());
    };
    let from = start.max(row.start).saturating_sub(row.start);
    let to = end.min(row.end).saturating_sub(row.start);
    if from >= to {
        return Line::raw(row.text.clone());
    }
    let characters: Vec<char> = row.text.chars().collect();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let head: String = characters[..from].iter().collect();
    if !head.is_empty() {
        spans.push(Span::raw(head));
    }
    spans.push(Span::styled(
        characters[from..to].iter().collect::<String>(),
        Style::new().add_modifier(Modifier::REVERSED),
    ));
    let tail: String = characters[to..].iter().collect();
    if !tail.is_empty() {
        spans.push(Span::raw(tail));
    }
    Line::from(spans)
}

/// 内容超出可见行数时的细线滚动条（与消息区同款：透明轨道 + `█` 滑块）。
fn render_scrollbar(frame: &mut Frame, inner: Rect, total: usize, height: usize, start: usize) {
    if height == 0 || total <= height || inner.width == 0 || inner.height == 0 {
        return;
    }
    let column = Rect {
        x: inner.x + inner.width.saturating_sub(SCROLLBAR_WIDTH),
        width: SCROLLBAR_WIDTH.min(inner.width),
        ..inner
    };
    if column.width == 0 {
        return;
    }
    let max_offset = total - height;
    let mut scrollbar = ScrollbarState::new(max_offset).position(start.min(max_offset));
    let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(None)
        .thumb_symbol("█")
        .style(theme::rich_style(theme::SCROLLBAR));
    frame.render_stateful_widget(bar, column, &mut scrollbar);
}

/// 画绿色粗光标：光标所在那一格填成绿色（黑字），宽字符连着占位格一起填。
///
/// 用自绘块替代终端光标（终端光标保持隐藏），可见性由闪烁相位控制（见 `render`）。
/// 绿色取亮绿（`LightGreen`）：在深色与浅色终端上都与黑字对比清楚。
fn paint_block_cursor(buffer: &mut Buffer, text: Rect, line: &str, row: u16, column: usize) {
    let y = text.y + row;
    if y >= text.y + text.height {
        return;
    }
    let x = text.x + column as u16;
    if x >= text.x + text.width {
        return;
    }
    // 光标所在列对应的字符宽度：宽字符要连右侧占位格一起染色，否则只白一半。
    let mut walked = 0usize;
    let mut cells = 1u16;
    for ch in line.chars() {
        let width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if walked >= column {
            cells = (width.max(1) as u16).min(text.width - (x - text.x));
            break;
        }
        walked += width;
    }
    let style = Style::new().bg(Color::LightGreen).fg(Color::Black);
    for offset in 0..cells.max(1) {
        let cell_x = x + offset;
        if cell_x >= text.x + text.width {
            break;
        }
        buffer[(cell_x, y)].set_style(style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::ApprovalMode;
    use ratatui::layout::Position;

    fn state() -> AppState {
        AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual)
    }

    #[test]
    fn height_covers_the_wrapped_input_lines() {
        let state = state();
        // 宽终端下空输入：一行占位（方框与组内区间不算在 height 里）。
        assert_eq!(height(&state, 40), 1);

        let mut state = state;
        state.composer.insert("中文测试");
        assert_eq!(height(&state, 40), 1);

        // 收窄到正文只剩 4 列（框内 = 4 正文 + 2 提示符 + 1 滚动条）：四个全角字折成两行，跟着长高。
        assert_eq!(body_width(4 + PROMPT_WIDTH + SCROLLBAR_WIDTH), 4);
        assert_eq!(height(&state, 4 + PROMPT_WIDTH + SCROLLBAR_WIDTH), 2);

        // 超过上限后在编辑器内滚动：输入本体不再继续长高。
        for _ in 0..10 {
            state.composer.newline();
            state.composer.insert("行");
        }
        assert_eq!(height(&state, 40), COMPOSER_MAX_LINES as u16);
    }

    #[test]
    fn model_menu_reserves_visible_rows_in_composer_group() {
        let mut state = state();
        state.model_menu.open(vec![
            crate::ui::fullscreen::input::model_menu::ModelMenuItem {
                selection: "model-a".to_string(),
                label: "模型 A".to_string(),
                detail: "profile-a/model-a".to_string(),
                is_current: false,
            },
            crate::ui::fullscreen::input::model_menu::ModelMenuItem {
                selection: "model-b".to_string(),
                label: "模型 B".to_string(),
                detail: "profile-b/model-b".to_string(),
                is_current: true,
            },
        ]);
        assert_eq!(menu_height(&state), 2);
        assert_eq!(
            group_height(&state, 80),
            2 + 2 + height(&state, 80),
            "模型菜单行数与输入本体一起计入输入区总高度"
        );
    }

    #[test]
    fn body_uses_the_full_width_without_side_borders() {
        // 无左右边框：正文可用宽度 = 整组宽度 - 左侧提示符 2 列 - 右侧 1 格滚动条。
        assert_eq!(inner_width(80), 80);
        assert_eq!(body_width(40), 40 - PROMPT_WIDTH - SCROLLBAR_WIDTH);
        // 整组高度 = 上下两条横线 + 组内各区间 + 输入本体。
        let state = state();
        assert_eq!(group_height(&state, 80), 2 + height(&state, 80));
    }

    #[test]
    fn box_inner_drops_only_the_top_and_bottom_line_rows() {
        assert_eq!(
            box_inner(Rect::new(3, 4, 20, 5)),
            Rect::new(3, 5, 20, 3),
            "只扣上下两行，左右宽度与起点保持整组几何"
        );
    }

    #[test]
    fn caret_position_wraps_at_the_body_width_and_stays_inside() {
        let text = Rect::new(1, 9, 5, 3);
        assert_eq!(caret_position(text, 0, 0), Some(Position::new(1, 9)));
        assert_eq!(caret_position(text, 1, 2), Some(Position::new(3, 10)));
        // 列到底（插入点在本行最后一个字符之后）按终端语义落到下一行行首。
        assert_eq!(caret_position(text, 0, 5), Some(Position::new(1, 10)));
        // 落出正文区（行或列越界）宁可不登记，也不把光标丢到框外。
        assert_eq!(caret_position(text, 3, 0), None);
        assert_eq!(caret_position(Rect::new(0, 0, 0, 2), 0, 0), None);
    }

    #[test]
    fn selection_is_painted_reversed_over_the_selected_characters() {
        // 行自带它在全文里的字符区间（`start`/`end`），选区也是全文字符下标。
        let row = ComposerRow {
            text: "abcdef".to_string(),
            start: 10,
            end: 16,
        };
        assert_eq!(styled_row(&row, None).spans.len(), 1, "没选区就是一行原样");

        // 选中 `cd`：切成三段，中间那段反白。
        let line = styled_row(&row, Some((12, 14)));
        let texts: Vec<&str> = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(texts, vec!["ab", "cd", "ef"]);
        assert!(line.spans[1]
            .style
            .add_modifier
            .contains(Modifier::REVERSED));

        // 选区跨到本行之外：只高亮交上的那一段。
        assert_eq!(styled_row(&row, Some((0, 12))).spans.len(), 2);
        // 选区完全不沾本行：不能凭空多画高亮。
        assert_eq!(styled_row(&row, Some((0, 5))).spans.len(), 1);
        assert_eq!(styled_row(&row, Some((16, 20))).spans.len(), 1);
    }
}
