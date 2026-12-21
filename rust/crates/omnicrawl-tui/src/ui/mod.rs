//! 渲染层：消息流、任务清单、待决面板、输入卡与底部单行 HUD。
//!
//! 消息区在渲染前先按真实列宽软折行，滚动窗口因此按显示行精确计算，
//! 不依赖终端自己的换行结果。
//!
//! `fullscreen/` 是 Python `omnicrawl/ui/fullscreen/` 的逐层对映实现（按目录
//! 对齐、行为与视觉对齐），上述模块是该对映层完成后要退役的早期简化页面。
//! 本层已按 Python 当前版式对齐：底部单行 HUD、输入区整组共用一个无边框细线组
//! （上下两条细横线，对映 Python `#composer-wrap`：任务清单 / 排队预览 / 提示 / 命令菜单 / 输入本体都在组内）、
//! `◆` 用户消息、`◇` 助手回复、无边框工具卡（`●` 状态点 + 缩进正文）。运行状态写在输入区上横线上。

pub mod composer;
pub mod conversation;
pub mod fullscreen;
pub mod hud;
pub mod image_preview;
pub mod panels;
pub mod queue;
pub mod settings;
pub mod splash;
pub mod startup_transition;

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use std::time::Instant;

use crate::state::AppState;
use crate::ui::fullscreen::terminal::theme;
use crate::ui::fullscreen::text::StyledText;

/// 底部单行 HUD 占一行（对映 CSS `#bottom-carousel { height: 1 }`）。
pub const HUD_HEIGHT: u16 = 1;

/// 输入框上方那行瞬时提示（拖选复制等）占一行：不进会话流，几秒后自散。
pub const NOTICE_LINE_HEIGHT: u16 = 1;

/// 三块刷新的内容版本号（用户要求把刷新分成**会话 / 输入框 / 底部**三块）。
///
/// 每块一个版本号：任何会改变该块显示内容的操作都要递增对应版本。事件循环把三块合起来
/// 判断「自上次绘制以来有没有变」，没变就整帧跳过绘制——空闲时 TUI 不再以 20fps 空转。
///
/// 三块的边界与 [`render`] 的分块函数一一对应：
///
/// | 块 | 内容 | 脏源 |
/// | --- | --- | --- |
/// | `conversation` | 消息流（含欢迎 Logo 与选区高亮） | 记录增删改、展开态、思考显示 |
/// | `composer` | 输入区整组（任务清单 / 排队预览 / 瞬时提示 / 命令菜单 / 输入本体 / 方框上的状态行）与待决面板 | 键盘鼠标输入、清单/队列/面板变化、状态行 spinner |
/// | `bottom` | 底部单行 HUD | 遥测刷新 |
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefreshVersions {
    /// 会话区。
    pub conversation: u64,
    /// 输入区整组与待决面板。
    pub composer: u64,
    /// 底部 HUD。
    pub bottom: u64,
}

impl RefreshVersions {
    pub fn bump_conversation(&mut self) {
        self.conversation = self.conversation.wrapping_add(1);
    }

    pub fn bump_composer(&mut self) {
        self.composer = self.composer.wrapping_add(1);
    }

    pub fn bump_bottom(&mut self) {
        self.bottom = self.bottom.wrapping_add(1);
    }
}

/// 一帧的各区几何：渲染与鼠标命中判定共用同一套布局计算，两者永远一致。
///
/// 与 Python 的 `#shell` 一致，自上而下是：会话区（吃剩余高度）→ 待决面板 →
/// **输入区组**（上下两条细横线之间：任务清单 → 排队预览 → 瞬时提示 → 命令菜单 → 输入本体）
/// → 底部 HUD。运行状态不占条带：它写在输入区的上横线上
/// （`─ ⠋ 正在调用 [ESC]────`，对映 Python 把状态放在输入框区域）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiAreas {
    pub hud: Rect,
    pub conversation: Rect,
    pub todos: Rect,
    pub panel: Rect,
    pub queue: Rect,
    /// 输入区方框之内的瞬时提示行（拖选复制等）。
    pub notice: Rect,
    /// 输入区方框之内的命令菜单（对映 Python `#composer-wrap` 里的菜单行预算）。
    pub menu: Rect,
    /// 输入区整组的上下细横线范围（对映 Python `#composer-wrap`）。
    pub composer_box: Rect,
    /// 组内的输入本体区域（不含上下横线）。
    pub composer: Rect,
}

/// 按当前状态把整屏切成固定条带；消息区吃剩余高度。
pub fn layout(area: Rect, state: &AppState) -> UiAreas {
    let width = area.width;
    let [conversation, panel, composer_box, hud] = Layout::vertical([
        // 消息区吃掉除固定条带外的全部高度；用 Fill 而不是 Min，避免多余空间落到布局末尾。
        Constraint::Fill(1),
        Constraint::Length(panels::panel_height(state, width)),
        // 输入区整组（含方框）：任务清单 / 排队预览 / 提示 / 菜单 / 输入本体都在框内。
        Constraint::Length(composer::group_height(state, width)),
        Constraint::Length(HUD_HEIGHT),
    ])
    .areas(area);
    // 组内各区排进上下横线之间（只扣上下两行，左右没有竖线）。排队预览按组宽折行。
    let queue_width = composer::inner_width(width);
    let [todos, queue, notice, menu, composer] = Layout::vertical([
        Constraint::Length(panels::todo_height(state)),
        Constraint::Length(queue::height(state, queue_width)),
        Constraint::Length(notice_line_height(state)),
        Constraint::Length(composer::menu_height(state)),
        Constraint::Fill(1),
    ])
    .areas(composer::box_inner(composer_box));
    UiAreas {
        hud,
        conversation,
        todos,
        panel,
        queue,
        notice,
        menu,
        composer_box,
        composer,
    }
}

/// 瞬时提示行的高度：有未见过的提示就占一行（输入区方框的组内高度也用它）。
pub(crate) fn notice_line_height(state: &AppState) -> u16 {
    if state.notice_line_text(Instant::now()).is_some() {
        NOTICE_LINE_HEIGHT
    } else {
        0
    }
}

/// 渲染一帧：设置面板打开时铺满整屏（对映 Python 的 `SettingsScreen` 模态页）。
pub fn render(frame: &mut Frame, state: &AppState, settings: Option<&settings::SettingsState>) {
    render_in(frame, frame.area(), state, settings);
}

/// 在指定区域内渲染主页（子代理窗口开左分栏时，右侧会话区走这里）。
pub fn render_in(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    settings: Option<&settings::SettingsState>,
) {
    if let Some(settings) = settings {
        // 设置面板铺满整屏，主输入框那一帧并不在屏上：插入点登记要清掉，否则终端光标
        // 还停在被盖住的输入框位置，输入法会把候选窗放到那里（面板里的编辑框另有落点）。
        state.set_composer_caret(None);
        settings::render::render(frame, frame.area(), settings);
        return;
    }
    let width = area.width;
    let regions = layout(area, state);

    // 三块刷新（用户要求）：会话 / 输入框 / 底部。三块各自的内容只在对应版本变化时才重建。
    conversation::render(frame, regions.conversation, state);
    render_composer_block(frame, regions, state, width);
    hud::render(frame, regions.hud, state);

    // 启动转场：先按正常最终布局画好整帧，再在缓冲上做字标遮罩与逐段淡入；
    // 坐标、字形与样式全部复用最终帧，不产生第二套布局。子代理分栏不走这里。
    if area == frame.area() {
        if let Some(transition) = state.startup_transition_frame() {
            startup_transition::apply(frame.buffer_mut(), area, regions, state, transition);
        }
    }
}

/// 输入块：待决面板 + 输入区整组（任务清单 → 排队预览 → 瞬时提示 → 命令菜单 → 输入本体，
/// 上横线写运行状态）。
///
/// 组内顺序与 Python `#composer-wrap` 一致：先画方框（含状态），再往框内写各组内容。
fn render_composer_block(frame: &mut Frame, regions: UiAreas, state: &AppState, width: u16) {
    panels::render_panel(frame, regions.panel, state, width);
    composer::render_box(frame, regions.composer_box, state);
    panels::render_todos(frame, regions.todos, state, width);
    queue::render(frame, regions.queue, state);
    render_notice_line(frame, regions.notice, state);
    composer::render_menu(frame, regions.menu, state);
    composer::render(frame, regions.composer, state);
}

/// 输入框上方那行瞬时提示（拖选复制等）：不进会话流，也不占消息区。
fn render_notice_line(frame: &mut Frame, area: Rect, state: &AppState) {
    let Some(text) = state.notice_line_text(Instant::now()) else {
        return;
    };
    if area.height == 0 || area.width == 0 {
        return;
    }
    let styled = StyledText::styled(&format!("  · {text}"), theme::TEXT_MUTED);
    frame.render_widget(
        Paragraph::new(hud::line_of(&styled, usize::from(area.width))),
        area,
    );
}

/// 按显示列宽折行；CJK 与 emoji 各占自己的列宽，阶段一按列断行，不做单词级避断。
pub fn wrap_display(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            lines.push(std::mem::take(&mut current));
            used = 0;
            continue;
        }
        let cell = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cell > width && used > 0 {
            lines.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push(ch);
        used += cell;
    }
    lines.push(current);
    lines
}

/// 按显示宽度截断富文本，保留原有样式；被截断时以弱化色的 `…` 收尾。
///
/// 消息流行与底部 HUD 行都按显示列宽切，不能按字节或字符数算——CJK 与 emoji
/// 各占自己的列宽（对映 Python 的 `text-overflow: ellipsis`）。
pub fn truncate_styled(text: &StyledText, width: usize) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    // 只数到「已超出 width」为止：超过一格就能判定需要省略号，不再看完整串。
    let mut seen = 0usize;
    let mut truncated = false;
    'measure: for span in text.spans() {
        for ch in span.text.chars() {
            seen += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if seen > width {
                truncated = true;
                break 'measure;
            }
        }
    }
    // 截断时留一格给省略号。
    let budget = if truncated { width - 1 } else { width };
    let mut used = 0usize;
    // 边遍历边按样式分段，同一样式的相邻字符合并成一个 span，避免大量碎片。
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut chunk = String::new();
    let mut chunk_style: Option<&str> = None;
    'collect: for span in text.spans() {
        for ch in span.text.chars() {
            let cell = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cell > budget {
                break 'collect;
            }
            used += cell;
            if chunk_style != Some(span.style.as_str()) {
                if let Some(style) = chunk_style {
                    spans.push(Span::styled(
                        std::mem::take(&mut chunk),
                        theme::rich_style(style),
                    ));
                }
                chunk_style = Some(span.style.as_str());
            }
            chunk.push(ch);
        }
    }
    if let Some(style) = chunk_style {
        spans.push(Span::styled(chunk, theme::rich_style(style)));
    }
    if truncated {
        spans.push(Span::styled("…", theme::rich_style(theme::TEXT_MUTED)));
    }
    spans
}

/// 截到指定显示宽度，超出时以 `…` 收尾。
pub fn fit(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let cell = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cell > width.saturating_sub(1) {
            break;
        }
        result.push(ch);
        used += cell;
    }
    result.push('…');
    result
}

pub fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0))
        .sum()
}

/// 左对齐补空格到指定显示宽度（先截断）。
pub fn pad(text: &str, width: usize) -> String {
    let fitted = fit(text, width);
    let used = display_width(&fitted);
    format!("{fitted}{}", " ".repeat(width.saturating_sub(used)))
}

/// 居中对齐到指定显示宽度。
pub fn center(text: &str, width: usize) -> String {
    let fitted = fit(text, width);
    let used = display_width(&fitted);
    let left = width.saturating_sub(used) / 2;
    format!(
        "{}{fitted}{}",
        " ".repeat(left),
        " ".repeat(width.saturating_sub(used + left))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_display_counts_cjk_columns() {
        assert_eq!(wrap_display("中文测试", 4), vec!["中文", "测试"]);
        assert_eq!(wrap_display("abcdef", 3), vec!["abc", "def"]);
        assert_eq!(wrap_display("第一行\n第二行", 20), vec!["第一行", "第二行"]);
        assert_eq!(wrap_display("", 5), vec![""]);
    }

    #[test]
    fn fit_keeps_display_width_and_marks_truncation() {
        assert_eq!(fit("abc", 5), "abc");
        assert_eq!(fit("中文字", 4), "中…");
        assert_eq!(display_width(&fit("中文测试中文", 6)), 5);
        assert_eq!(fit("abc", 0), "");
    }

    #[test]
    fn pad_and_center_reach_requested_width() {
        assert_eq!(pad("abc", 6), "abc   ");
        assert_eq!(display_width(&pad("中文", 6)), 6);
        assert_eq!(display_width(&center("中文", 6)), 6);
        assert_eq!(center("ab", 6), "  ab  ");
    }
}
