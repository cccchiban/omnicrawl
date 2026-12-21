//! 消息流：把记录渲染成显示行，并按滚动位置取出可见窗口。
//!
//! 版式对映 Python `#conversation` 与 `.message*` 系列：区内左右各 1 格内边距、
//! 右缘 1 格细滚动条。用户消息用实心 ◆ 对应助手的 ◇，附件与 Skill 建议随正文排版。
//! 思考段是暗底灰字斜体，工具卡无边框（`●` 状态点 + 缩进正文），运行状态行
//! 作为会话流里最后一条临时消息渲染（不再单占底部条带）。
//!
//! 记录先按真实列宽软折行，再进入窗口计算，因此终端自己的换行不会打乱滚动位置。
//!
//! 每行可带一个 [`LineHit`]：鼠标点击落在该行时由 [`hit_test`] 解析成工具卡展开 /
//! 收起动作（对映 Python `ToolDisclosure` 的提示行点击展开、展开态点击卡片收起），
//! 图片块的那几行解析成「用系统默认应用打开原图」。点击目标的解析不能只看「第几条记录」
//! ——同一条记录会折成多行，因此命中信息跟着显示行一起产出。

use std::cell::Ref;

use ratatui::layout::Rect;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use ratatui_image::sliced::{SignedPosition, SlicedImage};

use super::{display_width, fit, truncate_styled, wrap_display};
use crate::state::{AppState, ContinueTurnState, Record, ToolCard, ToolStatus, UserRecord};
use crate::ui::fullscreen::rendering::welcome_logo::{self, BADGE_SEGMENT_COUNT};
use crate::ui::fullscreen::rendering::widgets;
use crate::ui::fullscreen::rendering::{latex, markdown, tool_diff};
use crate::ui::fullscreen::terminal::theme;
use crate::ui::fullscreen::text::{StyleRuns, StyledText};
use crate::ui::image_preview;
use crate::ui::panels;

/// 工具卡正文在缩略态与展开态的行数上限（对映 Python `MAX_EXPANDED_BODY_LINES`）。
const TOOL_BODY_LIMIT: usize = widgets::MAX_EXPANDED_BODY_LINES;
/// 助手正文的显示前缀（对映 Python 工作台给 `AssistantMessage` 加的 `◇ `）。
const ASSISTANT_PREFIX: &str = "◇ ";
/// 缩略态正文保留的首部 / 尾部有效行数（对映 `HEAD_BODY_LINES` / `TAIL_BODY_LINES`）。
const TOOL_HEAD_LINES: usize = widgets::HEAD_BODY_LINES;
const TOOL_TAIL_LINES: usize = widgets::TAIL_BODY_LINES;
/// 正文相对标题的缩进（对映 `BODY_INDENT`，叠加在消息内边距之上）。
const TOOL_BODY_INDENT: &str = widgets::BODY_INDENT;
/// 省略区提示行文案（对映 `EXPAND_HINT`）。
const TOOL_EXPAND_HINT: &str = widgets::EXPAND_HINT;
/// 思考段默认折叠时展示的最新行数（对映 `ReasoningDisclosure.COLLAPSED_HEIGHT`）。
const REASONING_TAIL: usize = 5;
/// 会话区内边距（对映 CSS `#conversation { padding: 0 1 }`）。
pub const CONVERSATION_PAD: u16 = 1;
/// 右缘滚动条宽度（对映 Textual 的 1 格细滚动条）。
pub const SCROLLBAR_WIDTH: u16 = 1;
/// 单条消息的内边距（对映 CSS `.message { padding: 0 1 }`）。
const MESSAGE_PAD: &str = " ";
const USER_PREFIX: &str = " ◆ ";
/// 欢迎 Logo 的垂直下移行数（对映 CSS `#welcome-logo { offset: 0 4 }`）。
const LOGO_OFFSET_ROWS: usize = 4;

/// 一行显示行上的可点击目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineHit {
    /// 工具卡省略区的提示行：点击展开被省略的正文。
    ToolHint { call_id: String },
    /// 工具卡其余部分：处于展开态时点击收起。
    ToolCard { call_id: String },
    /// 后台任务卡的「立即结束」按钮：点击打断正在跑的长轮询（只有运行中的 monitor 卡有）。
    ToolStop { call_id: String },
    /// 失败提示行上的「重试」按钮：用原样的用户消息再提交一次（`index` 是失败记录下标）。
    RetryTurn { index: usize },
    /// 前台取消提示下的「继续」按钮：提交一条简洁的继续提示（`index` 是取消记录下标）。
    ContinueTurn { index: usize },
    /// 思考段：点击在折叠与展开之间切换（`index` 是该记录在消息流里的下标）。
    Reasoning { index: usize },
    /// 图片块的某一行：点击用系统默认应用打开这张图的原图。
    ///
    /// `key` 是图片锚点——工具卡用 `call_id`，用户消息用 `image_key`，两者共用同一份
    /// [`ImagePreviews`](crate::ui::image_preview::ImagePreviews)。终端里只有半块字形缩略图，
    /// 想看细节只能交给外部应用。
    OpenImage { key: String },
}

/// 工具卡标题行右侧的「立即结束」按钮。
///
/// 只有**还在跑**的后台任务卡才画它：点击打断该任务的 `wait_seconds` 长轮询，
/// 让模型侧那一轮 poll 立刻带着当前结果返回。按钮本身停在屏幕最右缘，与标题文本
/// 共用一行，标题过长时让位（截断）给按钮，越窄的窗口越早放弃绘制按钮。
const STOP_BUTTON: &str = "[立即结束]";
/// 子代理调用卡标题行右侧的「查看会话」按钮：点击打开该批次的上下文窗口。
///
/// 与「立即结束」同一位置规则（贴右缘、窄了就不画），两种按钮不会同时出现在一张卡上。
const VIEW_SESSION_BUTTON: &str = "[查看会话]";
/// 运行中工具卡标题行右侧的「停止」按钮：点击只打断这张卡对应的工具调用。
const STOP_TOOL_BUTTON: &str = "[ 停止 ]";
/// 按钮与其左侧内容之间至少留一格。
const STOP_BUTTON_GAP: usize = 1;
/// 失败提示上的重试按钮文案。
const RETRY_BUTTON: &str = "[ 重试 ]";
/// 前台取消提示下的继续按钮文案。
const CONTINUE_BUTTON: &str = "[ 继续 ]";
/// 继续按钮旁的快捷键提示（窄窗口放不下时省略，按钮本身仍可用）。
const CONTINUE_SHORTCUT_HINT: &str = " F6";
/// 已排入待执行时按钮旁的状态提示。
const CONTINUE_QUEUED_HINT: &str = " 已排入";

/// 卡片行内按钮的种类：点击命中后据此决定走哪条动作，避免同卡多个按钮误触。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardButtonKind {
    /// 后台任务卡（monitor）的「立即结束」：沿用既有 stop_monitor_poll。
    MonitorStop,
    /// 运行中工具卡的「[ 停止 ]」：按 call_id 调用 interrupt_tool_by_id。
    ToolStop,
    /// 子代理调用卡的「查看会话」：打开该批次的上下文窗口。
    ViewSession,
}
/// 回合失败提示的正文色（暗红）：与「成功」区分，但不像纯红那样刺眼。
const FAILURE_COLOR: Color = Color::Rgb(200, 90, 90);

/// 一行显示行在工具卡图片块里的位置。
///
/// 图片本身不在文本缓冲里，而是渲染时由 [`render`] 覆盖到占位行上。占位行因此必须记住
/// 自己属于哪个块、在块内第几行：滚到块中间时窗口里看不到首行，只能靠这两个数还原块的起点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRow {
    pub call_id: String,
    /// 本行在块内的行号（首行为 0）。
    pub offset: u16,
}

/// 显示行上一段链接文字：占显示列 `[start, start + width)`，点击目标为 `url`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpan {
    pub start: usize,
    pub width: usize,
    pub url: String,
}

/// 显示行 + 它承载的点击目标、图片标记与按钮格子。
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayLine {
    pub line: Line<'static>,
    content_start: u16,
    pub hit: Option<LineHit>,
    /// 图片块的占位行；`None` 表示普通文本行。
    pub image: Option<ImageRow>,
    /// 本行上卡片行内按钮占的列区间（显示列，相对行首）。悬停判定用它，
    /// 不必再按文本反推按钮在哪一格。`None` 表示本行没有按钮。
    pub button: Option<(u16, u16)>,
    /// 该按钮的种类（仅 `button` 为 `Some` 时有意义）。
    pub button_kind: Option<CardButtonKind>,
    /// 本行的链接文字区间（OSC 8 超链接用；普通行为空）。
    pub links: Vec<LinkSpan>,
}

impl DisplayLine {
    fn plain(line: Line<'static>) -> Self {
        Self {
            content_start: 0,
            line,
            hit: None,
            image: None,
            button: None,
            button_kind: None,
            links: Vec::new(),
        }
    }

    fn with_links(line: Line<'static>, links: Vec<LinkSpan>) -> Self {
        Self {
            links,
            ..Self::plain(line)
        }
    }

    fn with_hit(line: Line<'static>, hit: LineHit) -> Self {
        Self {
            hit: Some(hit),
            ..Self::plain(line)
        }
    }

    /// 工具卡标题行 + 它右侧的行内按钮。
    ///
    /// 整行仍是 `ToolCard`（点标题照旧收起卡片），按钮那几格单独登记列区间与种类：
    /// 悬停按它提亮，点击由 [`card_button_kind`] 分派到对应动作。
    fn with_button(
        line: Line<'static>,
        hit: LineHit,
        button: (u16, u16),
        kind: CardButtonKind,
    ) -> Self {
        Self {
            button: Some(button),
            button_kind: Some(kind),
            ..Self::with_hit(line, hit)
        }
    }

    /// 图片块的占位行：空白格 + 图片标记，点击用系统默认应用打开这张图。
    ///
    /// 图片自己吃掉这一行的点击（原先与卡片其余部分同效、点一下收起卡片）：缩略图只有半个
    /// 字符格的分辨率，用户在这里最想做的事是「给我看原图」；要收起卡片点标题行即可。
    fn image_placeholder(call_id: &str, offset: u16) -> Self {
        let hit = LineHit::OpenImage {
            key: call_id.to_string(),
        };
        Self {
            image: Some(ImageRow {
                call_id: call_id.to_string(),
                offset,
            }),
            ..Self::with_hit(Line::raw(""), hit)
        }
    }
}

pub fn render(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let text = text_area(area);
    // 窗口只取屏幕上真的要看的那几行：成本与屏幕高度相关，与总行数无关。
    let visible = visible_window(
        state,
        text.width,
        text.height as usize,
        state.scroll_from_bottom,
    );
    let total = visible.total;
    let start = visible.start;
    // 图片块的占位行要在文本之后覆盖上去，所以先把它们在窗口里的位置记下来再消费行。
    let blocks = image_blocks(&visible.lines);
    // 可见窗口内套上选区反显（鼠标拖选）；没有选区时直接搬走原行（按值消费，不再克隆一次）。
    let mut window: Vec<Line<'static>> = Vec::with_capacity(visible.lines.len());
    let mut window_links: Vec<Vec<LinkSpan>> = Vec::with_capacity(visible.lines.len());
    for (offset, rendered) in visible.lines.into_iter().enumerate() {
        let line = match selection_columns(state, start + offset) {
            Some((from, to)) => highlight_columns(rendered.line, from, to),
            None => rendered.line,
        };
        window.push(line);
        window_links.push(rendered.links);
    }
    frame.render_widget(Paragraph::new(window), text);
    apply_link_overlays(frame.buffer_mut(), text, &window_links);
    // 欢迎页徽标的三段跳转：渲染时把各段的屏幕矩形登记给鼠标命中（面板不画徽标时清空）。
    state.set_welcome_badge_areas(welcome_badge_areas(state, text, total, start));
    // 图片必须画在文本之后：占位行是空白格，先铺白再把图片写进同一批格子。
    for block in blocks {
        render_image_block(frame, text, state, &block);
    }
    render_scrollbar(
        frame,
        area,
        total,
        text.height as usize,
        state.scroll_from_bottom,
    );
}

/// 窗口里一个可见的图片块：哪张图、块的顶边落在窗口第几行。
struct VisibleImageBlock {
    call_id: String,
    left: u16,
    /// 块的首行（offset 0）在窗口里的行号。窗口只露出块的中段时它是**负数或零以上的推算值**，
    /// 由「所见行号 − 该行在块内的偏移」反推，图片因此能整块画出去而不用管裁切。
    top: i32,
}

/// 从可见窗口里挑出图片块：同一张卡的多行占位合并成一块，块的顶边由偏移反推。
fn image_blocks(lines: &[DisplayLine]) -> Vec<VisibleImageBlock> {
    let mut blocks: Vec<VisibleImageBlock> = Vec::new();
    for (row, line) in lines.iter().enumerate() {
        let Some(image) = line.image.as_ref() else {
            continue;
        };
        let top = row as i32 - i32::from(image.offset);
        match blocks
            .iter_mut()
            .find(|block| block.call_id == image.call_id)
        {
            // 同一块的多行只认最靠上的那个推算值：块顶在所有行上算出来都一样。
            Some(block) => block.top = block.top.min(top),
            None => blocks.push(VisibleImageBlock {
                call_id: image.call_id.clone(),
                left: line.content_start,
                top,
            }),
        }
    }
    blocks
}

/// 把一张缩略图画进它的占位区。
///
/// 位置用 `SlicedImage` 的有符号坐标表达：块顶可以落在渲染区之上（只露出下半张），
/// 由库自己按行裁切，这里不必先算可见行区间。
fn render_image_block(frame: &mut Frame, area: Rect, state: &AppState, block: &VisibleImageBlock) {
    let previews = state.image_previews().borrow();
    let Some(protocol) = previews.protocol(&block.call_id) else {
        return;
    };
    let position = SignedPosition {
        x: block.left as i16,
        y: block.top.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
    };
    frame.render_widget(SlicedImage::new(protocol, position), area);
}

/// 把每行上的链接文字包进 OSC 8 超链接序列，写进已渲染的终端缓冲。
///
/// Ratatui 的 `Span` 过滤控制字符，因此只能在 `Paragraph` 写完缓冲后再改 `Cell::symbol`：
/// 起始序列放进第一个被占用的格子、结束序列放进最后一个被占用的格子（宽字符只改承载字形的
/// 那一格），并用 `CellDiffOption::ForcedWidth` 声明原始列宽。先在未改写的缓冲上量好每行
/// 的占用列宽，再逐段写入，避免同一行后续链接把已写入的转义序列算进字符宽度。
fn apply_link_overlays(buffer: &mut Buffer, text: Rect, links: &[Vec<LinkSpan>]) {
    for (row, row_links) in links.iter().enumerate() {
        if row >= usize::from(text.height) {
            break;
        }
        // 绝大多数行没有链接：不为它们逐格扫描缓冲，避免每帧做一遍整块区域的宽度测量。
        if row_links.is_empty() {
            continue;
        }
        let y = text.y.saturating_add(row as u16);
        let right = usize::from(text.width);
        let mut cells: Vec<(usize, u16, u16)> = Vec::new();
        let mut column = 0usize;
        while column < right {
            let x = text.x.saturating_add(column as u16);
            let cell = &buffer[(x, y)];
            let width = unicode_width::UnicodeWidthStr::width(cell.symbol()).max(1);
            cells.push((column, x, width.min(u16::MAX as usize) as u16));
            column += width;
        }
        for link in row_links {
            let Some(url) = sanitize_osc8_url(&link.url) else {
                continue;
            };
            let end = link.start.saturating_add(link.width);
            if link.width == 0 || end <= link.start {
                continue;
            }
            let start_col = link.start.min(right);
            let end_col = end.min(right);
            if start_col >= end_col {
                continue;
            }
            let occupied: Vec<(u16, u16)> = cells
                .iter()
                .filter(|(column, _, _)| *column >= start_col && *column < end_col)
                .map(|&(_, x, width)| (x, width))
                .collect();
            let Some(&(first_x, _)) = occupied.first() else {
                continue;
            };
            let last_x = occupied.last().map(|&(x, _)| x).unwrap_or(first_x);
            let start_seq = format!("\x1b]8;;{url}\x1b\\");
            let end_seq = "\x1b]8;;\x1b\\";
            for &(x, width) in &occupied {
                let cell = &mut buffer[(x, y)];
                let mut symbol = cell.symbol().to_string();
                if x == first_x {
                    symbol.insert_str(0, &start_seq);
                }
                if x == last_x {
                    symbol.push_str(end_seq);
                }
                cell.set_symbol(&symbol);
                cell.set_diff_option(CellDiffOption::ForcedWidth(
                    std::num::NonZeroU16::new(width).unwrap_or(std::num::NonZeroU16::MIN),
                ));
            }
        }
    }
}

/// OSC 8 目标地址白名单校验：空串或含任何控制字符（ESC/BEL/换行等）的地址一律放弃该链接。
fn sanitize_osc8_url(url: &str) -> Option<String> {
    let cleaned: String = url.chars().filter(|ch| !ch.is_control()).collect();
    (!cleaned.is_empty() && cleaned == url).then_some(cleaned)
}

/// 把行内 `[from, to)` 显示列区间染上反显样式（选区高亮）。
///
/// 按字符逐个判定并重新合并同色段：宽字符占两列时整字选中/不选中，不会截半个字。
fn highlight_columns(line: Line<'static>, from: usize, to: usize) -> Line<'static> {
    if from >= to {
        return line;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buffer = String::new();
    let mut buffer_style: Option<Style> = None;
    let mut column = 0usize;
    for span in line.spans {
        for character in span.content.chars() {
            let width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
            let selected = column >= from && column < to;
            let style = if selected {
                span.style.add_modifier(Modifier::REVERSED)
            } else {
                span.style
            };
            if buffer_style != Some(style) {
                if !buffer.is_empty() {
                    spans.push(Span::styled(
                        std::mem::take(&mut buffer),
                        buffer_style.unwrap_or_default(),
                    ));
                }
                buffer_style = Some(style);
            }
            buffer.push(character);
            if width > 0 {
                column += width;
            }
        }
    }
    if !buffer.is_empty() {
        spans.push(Span::styled(buffer, buffer_style.unwrap_or_default()));
    }
    Line::from(spans)
}

/// 选区与某条显示行的列交集（`None` = 这一行没有选区）。
///
/// 单行选区取两端之间；跨行时首行取「起点列到行尾」、中间行整行、末行取「行首到终点列」。
fn selection_columns(state: &AppState, index: usize) -> Option<(usize, usize)> {
    let selection = state.selection()?;
    if selection.is_empty() {
        return None;
    }
    let ((start_line, start_col), (end_line, end_col)) = selection.normalized();
    if index < start_line || index > end_line {
        return None;
    }
    if start_line == end_line {
        return (end_col > start_col).then_some((start_col, end_col));
    }
    if index == start_line {
        Some((start_col, usize::MAX))
    } else if index == end_line {
        Some((0, end_col.max(1)))
    } else {
        Some((0, usize::MAX))
    }
}

/// 按显示列切出一行纯文本：`from..to`（显示列，`to` 传 `usize::MAX` 表示到行尾）。
fn slice_columns(line: &Line<'static>, from: usize, to: usize) -> String {
    let mut text = String::new();
    let mut column = 0usize;
    for span in &line.spans {
        for character in span.content.chars() {
            let width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
            if column >= from && column < to {
                text.push(character);
            }
            if width > 0 {
                column += width;
            }
            if column >= to {
                break;
            }
        }
        if column >= to {
            break;
        }
    }
    text.trim_end().to_string()
}

/// 把选区还原成纯文本（写剪切板用）：逐行按显示列切片、行尾空白去掉、`\n` 连接。
///
/// 两端空行丢掉、中间空行保留；选出来的全是空白时返回 `None`（不往剪切板写空内容）。
pub fn selection_text(state: &AppState, width: u16) -> Option<String> {
    let selection = state.selection()?;
    if selection.is_empty() {
        return None;
    }
    let ((start_line, start_col), (end_line, end_col)) = selection.normalized();
    let cache = cache_of(state, width);
    let total = cache.total;
    if start_line >= total {
        return None;
    }
    // 只取选区覆盖的那几行，不再为了复制而重建整段会话。
    let last = end_line.min(total.saturating_sub(1));
    let lines = cache.visible_slice(start_line, last + 1);
    let mut parts: Vec<String> = Vec::new();
    for (offset, line) in lines.iter().enumerate() {
        let index = start_line + offset;
        let from = if index == start_line { start_col } else { 0 };
        let to = if index == last {
            end_col.max(1)
        } else {
            usize::MAX
        };
        let from = from.max(usize::from(line.content_start));
        parts.push(slice_columns(&line.line, from, to));
    }
    while parts.first().is_some_and(|line| line.trim().is_empty()) {
        parts.remove(0);
    }
    while parts.last().is_some_and(|line| line.trim().is_empty()) {
        parts.pop();
    }
    let text = parts.join("\n");
    (!text.trim().is_empty()).then_some(text)
}

/// 会话文本区：扣掉左右内边距与右缘滚动条格（对映 CSS `#conversation { padding: 0 1 }`
/// 与 Textual 的 1 格滚动条）。滚动条格始终预留，内容长短变化时不会导致折行跳动。
pub fn text_area(area: Rect) -> Rect {
    let pad = CONVERSATION_PAD.min(area.width);
    let reserved = pad.saturating_mul(2).saturating_add(SCROLLBAR_WIDTH);
    let width = area
        .width
        .saturating_sub(reserved)
        .min(area.width.saturating_sub(pad))
        .max(1);
    Rect {
        x: area.x + pad,
        width,
        ..area
    }
}

/// 右缘 1 格细滚动条（对映 `#conversation` 的 scrollbar 设置）：内容不溢出时不画。
fn render_scrollbar(
    frame: &mut Frame,
    area: Rect,
    total: usize,
    height: usize,
    scroll_from_bottom: usize,
) {
    let Some(column) = scrollbar_column(area) else {
        return;
    };
    let Some(layout) = ScrollbarLayout::new(area.y, height, total) else {
        return;
    };
    let top = layout.thumb_row(scroll_from_bottom);
    let style = theme::rich_style(theme::SCROLLBAR);
    for row in top..top.saturating_add(layout.thumb_height) {
        frame.buffer_mut()[(column, row)].set_symbol("█").set_style(style);
    }
}

/// 会话区显示行的**分块增量缓存**（性能核心）。
///
/// 每条记录渲染出的显示行单独存一块，块与 `AppState::records` 的下标一一对应；
/// 只有被打上脏标记的记录之后的部分才会重算。于是：
///
/// - 流式追加正文只重算**最后一条记录**，而不是每次增量都重排整段会话；
/// - 帧渲染、鼠标命中、选区抽取与滚动条计算共用同一份行，不再各自重建；
/// - 显示不设行数上限（历史与单条超长正文都完整保留）；窗口由 `starts` 二分定位，
///   只复制屏幕上真的要看的那些行，与历史长度无关。
///
/// 缓存装在 `AppState` 里（`RefCell`）是因为渲染路径只拿得到 `&AppState`，
/// 与 `runtime_esc_area` 用 `Cell` 是同一思路。
pub struct ConversationCache {
    /// 缓存对应的文本区宽度：宽度变了整块重算（软折行结果依赖列宽）。
    width: u16,
    /// 会话最上方的欢迎块（Logo + 会话徽标）：始终作为显示行第一块，随对话一起
    /// 向上滚成历史画面；只属于显示层，不写进 `AppState::records`（不属于会话历史）。
    welcome: Vec<DisplayLine>,
    /// 欢迎块是否需要重算（宽度变化、Logo 动画推进、徽标悬停、新会话复位）。
    welcome_dirty: bool,
    /// 块 i = 记录 i 的显示行（含它前面那条分隔空行）；空块同样保留占位，保证下标对齐。
    chunks: Vec<Vec<DisplayLine>>,
    /// 块 i 的起始显示行号（已含欢迎块偏移，单调不减，空块的起点与下一块相同）。
    starts: Vec<usize>,
    /// 总显示行数（欢迎块 + 记录流含末尾那条空行）。
    total: usize,
    /// 还需要重算的起始记录下标；等于 `chunks.len()` 时缓存是干净的。
    dirty_from: usize,
    /// 上一次结算以来**尾部**新增的显示行数（新记录、正在流出的增量）。
    ///
    /// 读者滚上去看历史时，`AppState::hold_reading_position` 用这个数把滚动偏移一起推高，
    /// 画面上的同一行才不会被正在流出的正文顶走。
    tail_growth: usize,
    /// 已重算的记录块数（**只给测试**：钉住「流式只重算最后一条」的性能约定）。
    #[cfg(test)]
    pub rebuilds: usize,
}

impl Default for ConversationCache {
    fn default() -> Self {
        Self {
            width: 0,
            welcome: Vec::new(),
            welcome_dirty: true,
            chunks: Vec::new(),
            starts: Vec::new(),
            total: 0,
            dirty_from: 0,
            tail_growth: 0,
            #[cfg(test)]
            rebuilds: 0,
        }
    }
}

impl ConversationCache {
    /// 标记第 `index` 条记录（含）之后需要重算。
    pub fn mark_record_dirty(&mut self, index: usize) {
        self.dirty_from = self.dirty_from.min(index);
    }

    /// 只标记欢迎块失效：Logo 动画、徽标悬停这类变化不牵动下方任何记录块。
    pub fn mark_welcome_dirty(&mut self) {
        self.welcome_dirty = true;
    }

    /// 整块失效：记录被清空/重放、全局开关（思考显示、展开态）变化时用。
    pub fn mark_all_dirty(&mut self) {
        self.welcome_dirty = true;
        self.dirty_from = 0;
    }

    /// 取走「尾部新增的显示行数」，并清零（每帧结算一次）。
    pub fn take_tail_growth(&mut self) -> usize {
        std::mem::take(&mut self.tail_growth)
    }

    /// 取显示行区间 `[start, end)`。
    ///
    /// 先用 `starts.partition_point` 二分定位起始块，再只复制窗口覆盖到的几块：
    /// 成本是 `O(log 历史块数 + 窗口行数)`，拖动滚动条时不会每帧遍历整段历史。
    fn visible_slice(&self, start: usize, end: usize) -> Vec<DisplayLine> {
        let end = end.min(self.total);
        let start = start.min(end);
        let mut out: Vec<DisplayLine> = Vec::with_capacity(end - start);
        if start >= end {
            return out;
        }
        let mut from = start;
        // 欢迎块固定在显示行的最前面，先复制它落在窗口里的那一段。
        if from < self.welcome.len() {
            let to = end.min(self.welcome.len());
            out.extend(self.welcome[from..to].iter().cloned());
            from = to;
        }
        let mut index = if from < end {
            self.starts
                .partition_point(|&chunk_start| chunk_start <= from)
                .saturating_sub(1)
        } else {
            self.chunks.len()
        };
        while index < self.chunks.len() && from < end {
            let chunk = &self.chunks[index];
            let chunk_start = self.starts[index];
            let chunk_end = chunk_start + chunk.len();
            if chunk_end <= from {
                index += 1;
                continue;
            }
            if chunk_start >= end {
                break;
            }
            let begin = from.max(chunk_start) - chunk_start;
            let finish = end.min(chunk_end) - chunk_start;
            out.extend(chunk[begin..finish].iter().cloned());
            from = chunk_end;
            index += 1;
        }
        // 末尾空行落在窗口里时补上（它不属于任何块）。
        while out.len() + start < end {
            out.push(DisplayLine::plain(Line::raw("")));
        }
        out
    }

    /// 丢掉缓存已覆盖的记录（宽度变化、记录被清空时用）。
    fn reset_blocks(&mut self) {
        self.chunks.clear();
        self.starts.clear();
        self.total = 0;
        self.dirty_from = 0;
    }

    /// 欢迎块行数变了（徽标出现/消失）：下方各记录块的起始行整体平移。
    fn reindex_starts(&mut self) {
        let mut cursor = self.welcome.len();
        for (start, chunk) in self.starts.iter_mut().zip(self.chunks.iter()) {
            *start = cursor;
            cursor += chunk.len();
        }
        self.total = if self.chunks.is_empty() {
            cursor
        } else {
            cursor + 1
        };
    }

    /// 把缓存同步到 `state.records` 的当前内容；只重算脏掉的块。
    fn sync(&mut self, state: &AppState, width: u16) {
        let width = width.max(1);
        if self.width != width {
            self.width = width;
            self.welcome_dirty = true;
            self.reset_blocks();
            // 重排（换宽度）不是「尾部长高」，读者手里的位置无从保持。
            self.tail_growth = 0;
        }
        if self.welcome_dirty {
            self.welcome = if state.welcome_logo_visible() {
                welcome_logo_lines(state, width)
            } else {
                Vec::new()
            };
            self.welcome_dirty = false;
            self.reindex_starts();
        }
        // 这一轮要重算的行是不是只在尾部（新记录、最后一条的流式增量）？
        // 只有尾部增长才该推动读者的滚动偏移；展开上方某张工具卡让画面跟着跳是反人性。
        // 缓存还空着（首次建、整块重来）时没有「原来的画面」可言，一律不算。
        let total_before = self.total;
        let records_len = state.records.len();
        let mut tail_only = !self.chunks.is_empty()
            && self.dirty_from >= self.chunks.len().saturating_sub(1);
        // 记录被回滚 / 重放而变少：多出来的块丢掉，并从新的尾部起重算。
        if self.chunks.len() > records_len {
            self.chunks.truncate(records_len);
            self.starts.truncate(records_len);
            // 脏点只夹到新尾部之内：`mark_all_dirty` 置的 0 必须保留（整块都要重算）。
            self.dirty_from = self.dirty_from.min(records_len);
            // 记录变少不是「长高」，读者的位置不再有对应内容。
            tail_only = false;
        }
        // 从脏点起丢掉旧块，游标接在上一块末尾（没有块时从欢迎块末尾开始）。
        let truncate_to = self.dirty_from.min(self.chunks.len());
        self.chunks.truncate(truncate_to);
        self.starts.truncate(truncate_to);
        let mut cursor = match (self.starts.last(), self.chunks.last()) {
            (Some(start), Some(chunk)) => start + chunk.len(),
            _ => self.welcome.len(),
        };
        for index in truncate_to..records_len {
            let chunk = record_lines(state, index, width);
            #[cfg(test)]
            {
                self.rebuilds += 1;
            }
            self.starts.push(cursor);
            cursor += chunk.len();
            self.chunks.push(chunk);
        }
        self.dirty_from = records_len;
        // 记录流末尾还有一条空行（对映 Python 消息流段落之间的留白）；
        // 还没有记录时（首屏或 `/new` 之后）只显示欢迎块本身。
        self.total = if self.chunks.is_empty() {
            self.welcome.len()
        } else {
            cursor + 1
        };
        if tail_only {
            // 只记正向增长：尾部变短（思考段收口、卡片收起）时读者看到的内容其实没动，
            // 减回去反而会把他往前拖。
            self.tail_growth = self
                .tail_growth
                .saturating_add(self.total.saturating_sub(total_before));
        }
    }
}

/// 取出会话区显示行缓存（必要时增量重建），返回只读句柄。
///
/// `sync` 只读 `records` / 展开态等字段，不会回头再借用缓存本身，因此这里
/// 「先 `borrow_mut` 同步、再 `borrow` 读出」不会重入。
fn cache_of(state: &AppState, width: u16) -> Ref<'_, ConversationCache> {
    let cell = state.conversation_cache();
    {
        let mut cache = cell.borrow_mut();
        cache.sync(state, width);
    }
    cell.borrow()
}

fn image_rows(state: &AppState, key: &str, width: usize) -> Option<u16> {
    let mut previews = state.image_previews().borrow_mut();
    if !previews.shows_image(key) {
        return None;
    }
    previews.ensure_protocol(key, width as u16);
    Some(
        previews
            .block_size(key, width as u16)
            .map_or(0, |(_, height)| height),
    )
}

/// 全部记录的显示行（已按宽度折行，保留完整历史）。
///
/// 最前面永远是欢迎块（Logo + 会话徽标）：发消息后新内容接在它下面，对话变长时
/// 欢迎块跟记录流一起向上滚成历史画面（可上滑回看），但不会写进 `AppState::records`，
/// 因此不属于会话历史；`/new` 清空记录后它自然复位到首屏。
pub fn display_lines(state: &AppState, width: u16) -> Vec<DisplayLine> {
    let cache = cache_of(state, width);
    let len = cache.total;
    cache.visible_slice(0, len)
}

/// 会话区显示行总数（完整历史，不设上限）。
pub fn display_line_count(state: &AppState, width: u16) -> usize {
    cache_of(state, width).total
}

/// 会话区当前可见窗口：滚动条、选区高亮与渲染共用同一套窗口数学。
pub struct VisibleWindow {
    /// 窗口首行在显示行里的下标。
    pub start: usize,
    /// 显示行总数（完整历史，不设上限）。
    pub total: usize,
    /// 窗口内的显示行。
    pub lines: Vec<DisplayLine>,
}

/// 取会话区可见窗口：只复制屏幕上真的要看的那几行，与总行数无关。
pub fn visible_window(
    state: &AppState,
    width: u16,
    height: usize,
    scroll_from_bottom: usize,
) -> VisibleWindow {
    let cache = cache_of(state, width);
    let total = cache.total;
    let (start, end) = window_range(total, height, scroll_from_bottom);
    VisibleWindow {
        start,
        total,
        lines: cache.visible_slice(start, end),
    }
}

/// 单条记录的显示行：先放一条分隔空行，再按记录类型铺内容。
///
/// 「思考显示」关闭、或这条思考根本没有正文时，思考段整块不出现（连它上面那行空行也不占位），
/// 因此这里可能返回空块。单条正文不再按行数或字符数截断，完整铺出。
fn record_lines(state: &AppState, index: usize, width: u16) -> Vec<DisplayLine> {
    let width = width.max(1) as usize;
    let mut lines: Vec<DisplayLine> = Vec::new();
    let Some(record) = state.records.get(index) else {
        return lines;
    };
    if let Record::Reasoning(text) = record {
        if !state.show_thinking || !reasoning_has_content(text) {
            return lines;
        }
    }
    lines.push(DisplayLine::plain(Line::raw("")));
    match record {
        Record::User(message) => push_user(&mut lines, message, width, state),
        Record::Assistant(text) => push_assistant(&mut lines, text, width),
        Record::Reasoning(text) => push_reasoning(
            &mut lines,
            text,
            width,
            index,
            // 「默认展开」与「点了这一段」是同一个结果：整段铺开。
            !state.thinking_collapsed || state.is_reasoning_expanded(index),
            state.reasoning_visible_chars(index, text.chars().count()),
        ),
        Record::Notice(text) => push_prefixed(&mut lines, "· ", text, width, Color::DarkGray),
        Record::Failure { message, retryable } => {
            push_failure(&mut lines, message, *retryable, index, width, state)
        }
        Record::Tool(card) => push_tool(&mut lines, card, width, state),
        Record::SubagentWindow(notice) => {
            push_prefixed(&mut lines, "· ", &notice.line(), width, Color::DarkGray)
        }
    }
    lines
}

/// 运行状态行（`⠋ 正在调用` + `[ ESC ]`）：交给输入区方框画在**上边框**上。
pub struct RuntimeStatus {
    /// 整行的 spans（开头带一格右移）。
    pub spans: Vec<Span<'static>>,
    /// `[ ESC ]` 相对状态行起点的（列偏移, 显示宽度）：宿主据此登记可悬停/可点的格子。
    pub esc: Option<(u16, u16)>,
}

/// 构造运行状态行（画在输入区方框上边框）；没有状态时返回 `None`。
///
/// 按用户要求：整行右移一位（不贴着输入区上横线左缘）、状态文字白色加粗、只有 `[ ESC ]` 是灰色，
/// 鼠标悬停 `[ ESC ]` 时转成淡黄加粗。
pub fn runtime_status(state: &AppState, width: usize) -> Option<RuntimeStatus> {
    let line = runtime_status_line(state, width)?;
    Some(RuntimeStatus {
        spans: line.spans,
        esc: line.esc,
    })
}

/// 运行状态行的构造：右移一格 + spinner + 状态文本 + `[ ESC ]` 提示。
///
/// 与 Python `RuntimeStatus` 的差异是用户指定的配色：状态文字白色加粗（Python 用
/// muted），只有 `[ ESC ]` 保持灰色，悬停时才提亮成淡黄。
/// 状态文本按可用宽度收尾（Textual 会折行；这里保持单行不撑高消息区）。
fn runtime_status_line(state: &AppState, width: usize) -> Option<RuntimeStatusLine> {
    let text = match (&state.status, state.turn.is_running(), state.paused) {
        (Some(message), _, _) => message.clone(),
        (None, true, _) => "正在调用".to_string(),
        (None, false, true) => "已暂停：输入新消息即可继续".to_string(),
        (None, false, false) => return None,
    };
    let style = theme::rich_style(theme::ACCENT_WHITE).add_modifier(Modifier::BOLD);
    let running = state.turn.is_running();
    let hint = "[ ESC ]";
    let hint_width = display_width(hint);
    let f8_hint = "[ F8 停止工具 ]";
    let f8_width = display_width(f8_hint);
    let muted = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::BOLD);
    let mut spans: Vec<Span<'static>> = Vec::new();
    // 右移一位：紧贴输入区上横线左缘的状态看着像挤在起点上（用户要求）。
    let mut used = 1usize;
    spans.push(Span::raw(" "));
    if running {
        let frame_index = state
            .turn_started
            .map(|started| (started.elapsed().as_millis() / 80) as usize)
            .unwrap_or(0);
        let spinner = format!("{} ", panels::spinner_frame(frame_index));
        used += display_width(&spinner);
        spans.push(Span::styled(spinner, style));
    }
    // F8 提示只在有可停止工具且宽度足够时出现：窄窗口优先保住状态文本与 ESC，
    // 至少给状态留几列，不能把状态挤没。
    let show_f8 = running
        && state.has_stoppable_tools()
        && width >= used + f8_width + 1 + 1 + hint_width + 4;
    // 预留提示段宽度，状态文本超出就收尾。
    let reserve = if running {
        1 + hint_width + if show_f8 { f8_width + 1 } else { 0 }
    } else {
        0
    };
    let room = width.saturating_sub(used + reserve).max(1);
    let status_text = fit(&text, room);
    used += display_width(&status_text);
    spans.push(Span::styled(status_text, style));
    let mut esc = None;
    if running {
        if show_f8 {
            spans.push(Span::raw(" "));
            used += 1;
            spans.push(Span::styled(f8_hint.to_string(), muted));
            used += f8_width;
        }
        spans.push(Span::raw(" "));
        used += 1;
        // 悬停才提亮成黄色（用户要求：只有 ESC 是灰的，鼠标放上去显示黄色）。
        let hint_style = if state.runtime_esc_hover {
            theme::rich_style(theme::ACCENT_AMBER).add_modifier(Modifier::BOLD)
        } else {
            // 显式灰色：主题表里只有 `bright_black` 是显式灰（那是边框 token），
            // 这里直接写颜色，避免为了文案去动「与 Python 同名同值」的主题表。
            muted
        };
        esc = Some((used as u16, hint_width as u16));
        spans.push(Span::styled(hint.to_string(), hint_style));
    }
    Some(RuntimeStatusLine { spans, esc })
}

/// [`runtime_status_line`] 的返回值：spans 与 `[ ESC ]` 的位置。
struct RuntimeStatusLine {
    spans: Vec<Span<'static>>,
    esc: Option<(u16, u16)>,
}

/// 欢迎块的行数：下移留白 + 块字 + 徽标。
fn welcome_block_len(state: &AppState) -> usize {
    LOGO_OFFSET_ROWS + state.logo.text().split_lines().len()
}

/// 欢迎字标/徽标在屏幕上的实际行带（启动转场逐格遮罩用，与正常渲染同源）。
pub(crate) struct WelcomeScreenGeometry {
    /// 8 行块字的屏幕区域（只包含当前窗口里可见的行），逐列从左到右显露。
    pub wordmark: Option<Rect>,
    /// 块字下方会话徽标所在的行，完成字标后再淡入。
    pub badge: Option<Rect>,
}

/// 计算欢迎块的屏幕矩形；被滚出窗口或窗口不显示欢迎块时对应项为 `None`。
pub(crate) fn welcome_screen_geometry(
    state: &AppState,
    conversation: Rect,
) -> WelcomeScreenGeometry {
    let text = text_area(conversation);
    if text.width == 0 || text.height == 0 || !state.welcome_logo_visible() {
        return WelcomeScreenGeometry {
            wordmark: None,
            badge: None,
        };
    }
    let total = display_line_count(state, text.width);
    let (start, _) = window_range(total, usize::from(text.height), state.scroll_from_bottom);
    let visible_row = |line_index: usize| -> Option<u16> {
        if line_index >= total || line_index < start {
            return None;
        }
        let row = line_index - start;
        (row < usize::from(text.height)).then(|| text.y + row as u16)
    };
    let wordmark_first = LOGO_OFFSET_ROWS;
    let wordmark_end = LOGO_OFFSET_ROWS + welcome_logo::WELCOME_LOGO_LINES.len();
    let visible_first = wordmark_first.max(start);
    let visible_end = wordmark_end.min(start + usize::from(text.height));
    // 块字按最宽一行在文本区居中（与 centered_line 同一算法）；遮罩只覆盖
    // 实际字形包络列，避免把两侧空白算进「从左到右」的进度。
    let full_width = welcome_logo::welcome_logo_width();
    let content_left = usize::from(text.width).saturating_sub(full_width) / 2;
    let content_width = full_width.min(usize::from(text.width)) as u16;
    let wordmark = (visible_end > visible_first && content_width > 0).then(|| Rect {
        x: text.x + content_left as u16,
        y: text.y + (visible_first - start) as u16,
        width: content_width,
        height: (visible_end - visible_first) as u16,
    });
    let badge = state.logo.subtitle().and_then(|_| {
        let index = welcome_block_len(state).saturating_sub(1);
        visible_row(index).map(|y| Rect {
            x: text.x,
            y,
            width: text.width,
            height: 1,
        })
    });
    WelcomeScreenGeometry { wordmark, badge }
}

/// 欢迎 Logo 的显示行（会话显示内容的第一块，随对话一起滚动）：
/// 对映 CSS `#welcome-logo { position: absolute; offset: 0 4; padding: 0 2;
/// content-align: center top; text-wrap: nowrap }`。
///
/// 垂直下移 [`LOGO_OFFSET_ROWS`] 行、水平居中；块字比多数窗口宽，这里不折行：
/// 超出部分按 ratatui 的默认行为裁掉，避免把块字拆成两段错位。
fn welcome_logo_lines(state: &AppState, width: u16) -> Vec<DisplayLine> {
    let width = width as usize;
    let mut lines: Vec<DisplayLine> = (0..LOGO_OFFSET_ROWS)
        .map(|_| DisplayLine::plain(Line::raw("")))
        .collect();
    let rendered = state.logo.text().split_lines();
    let last = rendered.len().saturating_sub(1);
    for (index, line) in rendered.iter().enumerate() {
        // 徽标是最后一行：鼠标停在某一小段时只把那段描成淡黄色（块字与标签不动）。
        let line = match (
            index == last,
            state.welcome_badge_hover(),
            state.logo.subtitle(),
        ) {
            (true, Some(segment), Some(badge)) => highlight_badge_segment(line, badge, segment),
            _ => line.clone(),
        };
        lines.push(DisplayLine::plain(centered_line(&line, width)));
    }
    lines
}

/// 把徽标的第 `index` 段描成淡黄色（悬停态）。
///
/// 按**字符区间**重铺样式；启动转场只遮罩不改字形，同一个区间始终对得上。
fn highlight_badge_segment(line: &StyledText, badge: &StyledText, index: usize) -> StyledText {
    let Some(segment) = welcome_logo::badge_segments(badge).get(index).copied() else {
        return line.clone();
    };
    let plain: Vec<char> = line.plain().chars().collect();
    let styles = line.char_styles();
    let highlight = format!("{} bold", theme::ACCENT_AMBER);
    let mut runs = StyleRuns::new();
    for (position, ch) in plain.iter().enumerate() {
        let style = if position >= segment.start && position < segment.end {
            highlight.as_str()
        } else {
            styles.get(position).map(String::as_str).unwrap_or("")
        };
        runs.push_char(*ch, style);
    }
    runs.finish()
}

/// 欢迎页徽标可点段的屏幕矩形（顺序与 [`welcome_logo::badge_segments`] 一致）。
///
/// 徽标固定是**欢迎块的最后一行**（欢迎块永远排在显示内容最前面，随对话一起向上滚）。
/// 位置由文本区宽度与居中偏移算出，与 [`welcome_logo_lines`] 用同一套算法；
/// 徽标被滚出窗口或窗口不显示欢迎块时返回全 `None`。
fn welcome_badge_areas(
    state: &AppState,
    text: Rect,
    total: usize,
    start: usize,
) -> [Option<Rect>; BADGE_SEGMENT_COUNT] {
    let mut areas = [None; BADGE_SEGMENT_COUNT];
    if !state.welcome_logo_visible() || total == 0 {
        return areas;
    }
    let Some(badge) = state.logo.subtitle() else {
        return areas;
    };
    let index = welcome_block_len(state).saturating_sub(1);
    if index < start || index - start >= usize::from(text.height) {
        return areas;
    }
    let rendered = state.logo.text().split_lines();
    let Some(line) = rendered.last() else {
        return areas;
    };
    let left = usize::from(text.width).saturating_sub(line.display_width()) / 2;
    let plain: Vec<char> = badge.plain().chars().collect();
    let column = |position: usize| -> usize {
        let prefix: String = plain[..position.min(plain.len())].iter().collect();
        display_width(&prefix)
    };
    for (slot, segment) in welcome_logo::badge_segments(badge).into_iter().enumerate() {
        let from = left + column(segment.start);
        let to = (left + column(segment.end)).min(usize::from(text.width));
        if to <= from {
            continue;
        }
        areas[slot] = Some(Rect {
            x: text.x + from as u16,
            y: text.y + (index - start) as u16,
            width: (to - from) as u16,
            height: 1,
        });
    }
    areas
}

/// 一行富文本水平居中（左侧补空格，不动原有样式）。
fn centered_line(text: &StyledText, width: usize) -> Line<'static> {
    let used = text.display_width();
    let left = width.saturating_sub(used) / 2;
    let mut spans: Vec<Span<'static>> = Vec::new();
    if left > 0 {
        spans.push(Span::raw(" ".repeat(left)));
    }
    spans.extend(text.to_spans());
    Line::from(spans)
}

/// 从底部起取可见窗口：`scroll_from_bottom` 为向上滚过的行数，滚到顶就停在最早的行。
pub fn window(
    lines: &[DisplayLine],
    height: usize,
    scroll_from_bottom: usize,
) -> Vec<Line<'static>> {
    let (start, end) = window_range(lines.len(), height, scroll_from_bottom);
    lines[start..end]
        .iter()
        .map(|rendered| rendered.line.clone())
        .collect()
}

/// 会话区右缘那条 1 格滚动条的列（终端太窄时没有）。
pub fn scrollbar_column(area: Rect) -> Option<u16> {
    if area.width < SCROLLBAR_WIDTH.saturating_add(2) {
        return None;
    }
    Some(area.x + area.width - SCROLLBAR_WIDTH)
}

struct ScrollbarLayout {
    origin: u16,
    thumb_height: u16,
    travel: usize,
    max_offset: usize,
}

fn scale_rounded(value: usize, to: usize, from: usize) -> usize {
    ((value as u128 * to as u128 + (from / 2) as u128) / from as u128) as usize
}

impl ScrollbarLayout {
    fn new(origin: u16, height: usize, total: usize) -> Option<Self> {
        if height < 2 || total <= height {
            return None;
        }
        let thumb = scale_rounded(height, height, total).clamp(1, height - 1);
        Some(Self {
            origin,
            thumb_height: thumb as u16,
            travel: height - thumb,
            max_offset: total - height,
        })
    }

    fn thumb_row(&self, scroll: usize) -> u16 {
        let offset = self.max_offset.saturating_sub(scroll);
        self.origin + scale_rounded(offset, self.travel, self.max_offset) as u16
    }

    fn hit_thumb(&self, scroll: usize, row: u16) -> bool {
        let top = self.thumb_row(scroll);
        (top..top.saturating_add(self.thumb_height)).contains(&row)
    }

    fn scroll_for_row(&self, row: u16) -> usize {
        self.scroll_for_top(row.saturating_sub(self.origin).saturating_sub(self.thumb_height / 2))
    }

    fn scroll_for_top(&self, top: u16) -> usize {
        let from_bottom = self.travel.saturating_sub(usize::from(top));
        scale_rounded(from_bottom, self.max_offset, self.travel)
    }

    fn drag_scroll(&self, anchor_row: u16, anchor_scroll: usize, row: u16) -> usize {
        if row == anchor_row {
            return anchor_scroll.min(self.max_offset);
        }
        let grab = anchor_row.saturating_sub(self.thumb_row(anchor_scroll));
        self.scroll_for_top(row.saturating_sub(self.origin).saturating_sub(grab))
    }
}

fn scrollbar_layout(state: &AppState, area: Rect) -> Option<ScrollbarLayout> {
    let total = display_line_count(state, text_area(area).width);
    ScrollbarLayout::new(area.y, area.height as usize, total)
}

pub fn scroll_offset_for_row(state: &AppState, area: Rect, row: u16) -> Option<usize> {
    if !(area.y..area.bottom()).contains(&row) {
        return None;
    }
    Some(scrollbar_layout(state, area).map_or(0, |layout| layout.scroll_for_row(row)))
}

#[derive(Default)]
pub(crate) struct ScrollbarDrag {
    anchor: Option<(u16, usize)>,
    last_row: u16,
}

impl ScrollbarDrag {
    pub(crate) fn is_active(&self) -> bool {
        self.anchor.is_some()
    }
    pub(crate) fn handle(
        &mut self,
        state: &mut AppState,
        viewport: Rect,
        mouse: &crossterm::event::MouseEvent,
    ) -> bool {
        use crossterm::event::{
            MouseButton::Left,
            MouseEventKind::{Down, Drag, Up},
        };
        match mouse.kind {
            Down(Left) => {
                self.anchor = None;
                let area = super::layout(viewport, state).conversation;
                if scrollbar_column(area) != Some(mouse.column)
                    || !(area.y..area.bottom()).contains(&mouse.row)
                {
                    return false;
                }
                let Some(layout) = scrollbar_layout(state, area) else {
                    return false;
                };
                if !layout.hit_thumb(state.scroll_from_bottom, mouse.row) {
                    state.set_scroll_from_bottom(layout.scroll_for_row(mouse.row));
                }
                self.anchor = Some((mouse.row, state.scroll_from_bottom.min(layout.max_offset)));
            }
            Drag(Left) | Up(Left) => {
                let Some((row, scroll)) = self.anchor else {
                    return false;
                };
                if mouse.kind == Up(Left) {
                    self.anchor = None;
                }
                if mouse.row == self.last_row {
                    return true;
                }
                let area = super::layout(viewport, state).conversation;
                if let Some(layout) = scrollbar_layout(state, area) {
                    state.set_scroll_from_bottom(layout.drag_scroll(row, scroll, mouse.row));
                }
            }
            _ => return false,
        }
        self.last_row = mouse.row;
        true
    }
}

/// 可见窗口在全部显示行里的下标区间；`height` 为 0 时是空区间。
pub fn window_range(total: usize, height: usize, scroll_from_bottom: usize) -> (usize, usize) {
    if height == 0 {
        return (0, 0);
    }
    let offset = scroll_from_bottom.min(total.saturating_sub(height));
    let end = total - offset;
    (end.saturating_sub(height), end)
}

/// 点击落在消息区第 `row` 行（区内相对行号）时的目标。
///
/// 行号先换算成全部显示行里的绝对下标（与 [`render`] 同一套文本区宽度与滚动计算），
/// 再取该行的命中信息；越界或该行没有目标时返回 `None`。
pub fn hit_test(
    state: &AppState,
    area: Rect,
    scroll_from_bottom: usize,
    row: usize,
) -> Option<LineHit> {
    let text = text_area(area);
    let cache = cache_of(state, text.width);
    let (start, end) = window_range(
        cache.total,
        text.height as usize,
        scroll_from_bottom,
    );
    let index = start.checked_add(row)?;
    if index >= end {
        return None;
    }
    cache
        .visible_slice(index, index + 1)
        .into_iter()
        .next()?
        .hit
}

/// 会话区第 `row` 行（区内相对行号）上标题按钮占的列区间；那行没有按钮时 `None`。
///
/// 列区间由渲染路径随显示行一起算好（`DisplayLine::button`），这里只做窗口换算，
/// 因此悬停判定与真正画出来的格子永远一致。两种按钮（「立即结束」/「查看会话」）
/// 共用这条登记，点哪个由 [`LineHit`] 与按钮归属共同决定。
///
/// 只管工具卡标题行右缘的行内按钮：整行可点的按钮（失败的「重试」）走 [`LineHit`] 判定，
/// 若也登记在这里，`on_card_button` 会把它当成卡片按钮而抢先吞掉点击。
pub fn card_button_columns(
    state: &AppState,
    area: Rect,
    scroll_from_bottom: usize,
    row: usize,
) -> Option<(u16, u16)> {
    let text = text_area(area);
    let cache = cache_of(state, text.width);
    let (start, end) = window_range(
        cache.total,
        text.height as usize,
        scroll_from_bottom,
    );
    let index = start.checked_add(row)?;
    if index >= end {
        return None;
    }
    cache.visible_slice(index, index + 1).first()?.button
}

/// 会话区第 `row` 行（区内相对行号）上卡片行内按钮的种类；那行没有按钮时 `None`。
///
/// 与 [`card_button_columns`] 走同一套缓存与窗口换算，悬停/点击据此区分同一张卡上的
/// 「[ 停止 ]」与「查看会话」，不会把查看会话的点击误判成停止工具。
pub fn card_button_kind(
    state: &AppState,
    area: Rect,
    scroll_from_bottom: usize,
    row: usize,
) -> Option<CardButtonKind> {
    let text = text_area(area);
    let cache = cache_of(state, text.width);
    let (start, end) = window_range(
        cache.total,
        text.height as usize,
        scroll_from_bottom,
    );
    let index = start.checked_add(row)?;
    if index >= end {
        return None;
    }
    cache.visible_slice(index, index + 1).first()?.button_kind
}

/// 会话区第 `row` 行上 `[ 继续 ]` 按钮实际占的列区间（相对文本区左缘）；不是继续按钮行时 `None`。
/// 悬停与点击都按它判定，只认按钮字符本身，不把缩进、F6 提示或行尾空白算进去。
pub fn continue_button_columns(
    state: &AppState,
    area: Rect,
    scroll_from_bottom: usize,
    row: usize,
) -> Option<(u16, u16)> {
    let text = text_area(area);
    let cache = cache_of(state, text.width);
    let (start, end) = window_range(
        cache.total,
        text.height as usize,
        scroll_from_bottom,
    );
    let index = start.checked_add(row)?;
    if index >= end {
        return None;
    }
    let line = cache.visible_slice(index, index + 1).into_iter().next()?;
    if !matches!(&line.hit, Some(LineHit::ContinueTurn { .. })) {
        return None;
    }
    let mut column = 0u16;
    for span in &line.line.spans {
        if span.content.as_ref() == CONTINUE_BUTTON {
            return Some((column, display_width(span.content.as_ref()) as u16));
        }
        column = column.saturating_add(display_width(span.content.as_ref()) as u16);
    }
    None
}

/// 会话区第 `row` 行（区内相对行号）对应的显示行下标；越界返回 `None`。
///
/// 与 [`render`] 同一套文本区宽度与滚动计算，因此鼠标命中、选区和绘制不会错位。
pub fn line_index(
    state: &AppState,
    area: Rect,
    scroll_from_bottom: usize,
    row: usize,
) -> Option<usize> {
    let text = text_area(area);
    let total = display_line_count(state, text.width);
    let (start, end) = window_range(total, text.height as usize, scroll_from_bottom);
    let index = start.checked_add(row)?;
    (index < end).then_some(index)
}

/// 正文采样：超出上限时保留首尾各两行有效行，中间以可点击提示行代替。
///
/// 对映 Python `ToolDisclosure._body_parts`：先按非空行判断是否真的需要缩略
/// （有效行不超过上限时原样显示），再把首尾有效行与省略的有效行数一并返回。
///
/// `write_file` / `Edit_file` 豁免折叠（对映 `UNLIMITED_TOOL_NAMES`）：文件变更
/// 预览本身就是「首尾两行看不出改了什么」，所以保持完整正文。判定用归一化后的
/// operation（Python 那边直接比对原工具名，命名空间前缀下 Rust 这里更宽松一点）。
pub fn collapsed_body(
    tool_name: &str,
    body: &StyledText,
) -> (Vec<StyledText>, usize, Vec<StyledText>) {
    let parts = body.split_lines();
    if tool_diff::is_file_change_tool(tool_name) || parts.len() <= TOOL_BODY_LIMIT {
        return (parts, 0, Vec::new());
    }
    let effective: Vec<&StyledText> = parts.iter().filter(|line| !line.is_blank()).collect();
    if effective.len() <= TOOL_BODY_LIMIT {
        return (parts, 0, Vec::new());
    }
    let head: Vec<StyledText> = effective[..TOOL_HEAD_LINES]
        .iter()
        .map(|line| (*line).clone())
        .collect();
    let tail: Vec<StyledText> = effective[effective.len() - TOOL_TAIL_LINES..]
        .iter()
        .map(|line| (*line).clone())
        .collect();
    let hidden = effective.len() - TOOL_HEAD_LINES - TOOL_TAIL_LINES;
    (head, hidden, tail)
}

fn push_user(lines: &mut Vec<DisplayLine>, message: &UserRecord, width: usize, state: &AppState) {
    let start = lines.len();
    let indent = display_width(USER_PREFIX);
    let indent = if width >= indent + 2 { indent } else { 0 };
    let available = width - indent;
    let muted = theme::rich_style(theme::TEXT_MUTED);
    let (text, documents) = message
        .text
        .rsplit_once("\n\n粘贴的文档：\n")
        .filter(|(_, paths)| {
            message.documents.is_empty()
                && !paths.is_empty()
                && paths
                    .lines()
                    .all(|path| std::path::Path::new(path).is_absolute())
        })
        .unwrap_or((&message.text, ""));
    let (body, suggestions) = omnicrawl_host::tools::split_suggestion(text);
    let (body, images) = body
        .rsplit_once("\n\n粘贴的图片已保存：\n")
        .filter(|(_, paths)| {
            !paths.is_empty()
                && paths
                    .lines()
                    .all(|line| line.starts_with("[ #") && line.contains("] → "))
        })
        .unwrap_or((&body, ""));
    if !body.is_empty() {
        for row in wrap_display(&body.replace('\r', ""), available) {
            lines.push(DisplayLine::plain(Line::raw(row)));
        }
    }
    let paths = message
        .documents
        .iter()
        .map(String::as_str)
        .chain(documents.lines());
    for path in paths.chain(images.lines()) {
        for row in wrap_display(path, available) {
            lines.push(DisplayLine::plain(Line::styled(row, muted)));
        }
    }
    if message.has_images() {
        match image_rows(state, &message.image_key, available) {
            Some(rows @ 1..) => {
                for offset in 0..rows {
                    lines.push(DisplayLine::image_placeholder(&message.image_key, offset));
                }
            }
            status => {
                let text = if status.is_some() {
                    "正在准备图片…"
                } else {
                    "图片预览不可用"
                };
                for row in wrap_display(text, available) {
                    lines.push(DisplayLine::plain(Line::styled(row, muted)));
                }
            }
        }
    }
    for suggestion in suggestions {
        push_skill_suggestion(lines, &suggestion, available);
    }
    if indent == 0 {
        return;
    }
    let accent = Style::new().fg(Color::Cyan);
    let last = lines.len().saturating_sub(1);
    for (index, row) in lines.iter_mut().enumerate().skip(start) {
        let marker = if index == start {
            Span::styled(USER_PREFIX, accent.add_modifier(Modifier::BOLD))
        } else {
            let rail = if index == last { " ╰ " } else { " │ " };
            Span::styled(rail, accent.add_modifier(Modifier::DIM))
        };
        row.content_start = indent as u16;
        row.line.spans.insert(0, marker);
    }
}

fn push_skill_suggestion(lines: &mut Vec<DisplayLine>, suggestion: &str, width: usize) {
    let names = suggestion
        .trim_start_matches(omnicrawl_host::tools::SKILL_SUGGESTION_PREFIX)
        .trim_end_matches('。');
    let longest = names.split('、').map(display_width).max().unwrap_or(0);
    let label = if width >= display_width("建议 Skill  ") + longest {
        "建议 Skill  "
    } else {
        "建议  "
    };
    let muted = theme::rich_style(theme::TEXT_MUTED);
    let mut indent = display_width(label);
    let mut row = Line::default();
    if width < indent + longest {
        for chunk in wrap_display(label.trim_end(), width) {
            lines.push(DisplayLine::plain(Line::styled(chunk, muted)));
        }
        indent = 0;
    } else {
        row.push_span(Span::styled(label, muted));
    }
    let separator = " · ";
    for name in names.split('、') {
        for chunk in wrap_display(name, width - indent) {
            if row.width() > indent {
                if row.width() + display_width(separator) + display_width(&chunk) > width {
                    lines.push(DisplayLine::plain(row));
                    row = Line::raw(" ".repeat(indent));
                } else {
                    row.push_span(Span::styled(separator, muted));
                }
            }
            row.push_span(Span::styled(chunk, Style::new().fg(Color::Cyan)));
        }
    }
    lines.push(DisplayLine::plain(row));
}

/// 助手正文：先 LaTeX 归一到 Unicode，再走对映层 Markdown 渲染，完整铺开不截断。
///
/// 与 Python `AssistantMessage` 同一句——`render_markdown(format!("{display_prefix}{}",
/// latex_to_text(body)))`，行首的 `◇ ` 也算在 Markdown 文本里。渲染出来的富文本按真实列宽
/// 软折行（行首保留 CSS `.message { padding: 0 1 }` 的 1 格内边距），以便滚动窗口的行数
/// 计算保持准确。
fn push_assistant(lines: &mut Vec<DisplayLine>, text: &str, width: usize) {
    // 正文先 LaTeX 归一（行首数学围栏要求 `$`/`$$` 从行首开始），再整段走 Markdown 渲染。
    let body = text.strip_prefix("◇ ").unwrap_or(text);
    // 首行行首要放 `◇ `，先按扣除它的窄预算排版，避免分隔线/表格首行被撑出屏幕再折一次。
    let head_width = width
        .saturating_sub(display_width(MESSAGE_PAD) + display_width(ASSISTANT_PREFIX))
        .max(1);
    let block = markdown::render_markdown_with_width(
        &latex::latex_to_text_with_width(body, head_width),
        head_width,
    );
    push_markdown(lines, &block, width, ASSISTANT_PREFIX);
}

/// 把一段对映层富文本铺成显示行：每行按列宽软折行，续行同样带 1 格内边距。
///
/// `prefix` 会捕到**第一行的行首**。这一点与 Python 略有不同：Python 把 `◇ `
/// 直接拼在 Markdown 源码前面（`RichMarkdown("◇ " + …)`），于是首行的 `#` 不在行首，
/// 「首行就是标题」这类语法解析不出来。这里改成渲染后再补前缀（见 README 已知差异）。
///
/// 折行时续行按行首结构前缀（列表圆点、序号、引用竖线）缩进对齐，悬挂缩进不会被折行打断。
fn push_markdown(lines: &mut Vec<DisplayLine>, block: &StyledText, width: usize, prefix: &str) {
    let pad = display_width(MESSAGE_PAD);
    let body = width.saturating_sub(pad).max(1);
    // 首行行首要放 `◇ `：首行预算相应收窄，否则整行会被撑出屏幕再被终端折一次。
    let head = body.saturating_sub(display_width(prefix)).max(1).min(body);
    let mut leading_table = block.spans().first().is_some_and(|span| {
        span.style == "dim" && span.text.starts_with('┌')
    });
    for (index, line) in block.split_lines().iter().enumerate() {
        leading_table &= !line.is_empty();
        // 代码块里的 `• ` / `1. ` 是内容，不是列表标记：不给它算悬挂缩进。
        let indent = if markdown::is_code_line(line) {
            0
        } else {
            markdown::hanging_indent(&line.plain())
        };
        let first = if index == 0 { head } else { body };
        let rest = body.saturating_sub(indent).max(1);
        for (row_index, row) in wrap_markdown_line(line, first, rest).into_iter().enumerate() {
            let mut cells: Vec<Span<'static>> = vec![Span::raw(MESSAGE_PAD.to_string())];
            if index == 0 && row_index == 0 && !prefix.is_empty() {
                cells.push(Span::raw(prefix.to_string()));
            } else if leading_table {
                cells.push(Span::raw(" ".repeat(display_width(prefix))));
            } else if row_index > 0 && indent > 0 {
                cells.push(Span::raw(" ".repeat(indent)));
            }
            let prefix_width: usize = cells
                .iter()
                .map(|span| display_width(span.content.as_ref()))
                .sum();
            cells.extend(row.spans);
            let links: Vec<LinkSpan> = row
                .links
                .into_iter()
                .map(|mut link| {
                    link.start += prefix_width;
                    link
                })
                .collect();
            lines.push(DisplayLine::with_links(Line::from(cells), links));
        }
    }
}

fn push_prefixed(
    lines: &mut Vec<DisplayLine>,
    prefix: &str,
    text: &str,
    width: usize,
    color: Color,
) {
    // 行首的 MESSAGE_PAD 对映 CSS `.message { padding: 0 1 }`（所有消息共用）。
    let head_width = display_width(MESSAGE_PAD) + display_width(prefix);
    let body_width = width.saturating_sub(head_width).max(1);
    let style = Style::new().fg(color);
    for (index, chunk) in wrap_display(&text.replace('\r', ""), body_width)
        .iter()
        .enumerate()
    {
        let head = if index == 0 {
            format!("{MESSAGE_PAD}{prefix}")
        } else {
            " ".repeat(head_width)
        };
        lines.push(DisplayLine::plain(Line::from(vec![
            Span::styled(head, style),
            Span::styled(chunk.clone(), style),
        ])));
    }
}

/// 回合失败的提示行：暗红色正文 + 可选的「重试」按钮（蓝色，悬停转淡黄）。
///
/// 按钮单独占一行，接在正文之后缩进对齐——失败正文常常折成多行，把按钮放在正文
/// 右侧会随窗口宽度飘。点击它等于用原样的用户消息再提交一次（见 `retry_failure`）。
fn push_failure(
    lines: &mut Vec<DisplayLine>,
    message: &str,
    retryable: bool,
    index: usize,
    width: usize,
    state: &AppState,
) {
    push_prefixed(lines, "· ", message, width, FAILURE_COLOR);
    if retryable {
        let hovered = state.retry_button_hover() == Some(index);
        let style = if hovered {
            theme::rich_style(theme::ACCENT_AMBER).add_modifier(Modifier::BOLD)
        } else {
            theme::rich_style(theme::ACCENT_BLUE).add_modifier(Modifier::BOLD)
        };
        let indent = MESSAGE_PAD.to_string();
        // 整行就是按钮（缩进 + 文案），因此用 `with_hit` 登记命中，**不**占用 `button` 列区间：
        // 那个字段表示「工具卡标题行右缘的行内按钮」，`on_card_button` 一旦命中就会跳过
        // 重试按钮的悬停与点击分派——重试按钮画出来却点不动、也不变淡黄。
        lines.push(DisplayLine::with_hit(
            Line::from(vec![
                Span::raw(indent),
                Span::styled(RETRY_BUTTON.to_string(), style),
            ]),
            LineHit::RetryTurn { index },
        ));
        return;
    }
    push_continue_button(lines, index, width, state);
}

/// 前台取消提示下的「[ 继续 ]」按钮行（与失败重试同一版式：单独一行，仅按钮字符可点）。
///
/// 窄窗口放不下按钮时整行省略（F6 与状态行提示仍可用）；放得下按钮但放不下 F6/状态
/// 提示时只省略尾巴文案，不挤压按钮本身。已排入待执行时不登记命中，防止连击。
fn push_continue_button(
    lines: &mut Vec<DisplayLine>,
    index: usize,
    width: usize,
    state: &AppState,
) {
    let continue_state = state.continue_button_state(index);
    if continue_state == ContinueTurnState::Unavailable {
        return;
    }
    let indent = MESSAGE_PAD.to_string();
    let indent_width = display_width(&indent);
    let button_width = display_width(CONTINUE_BUTTON);
    if width < indent_width + button_width {
        return;
    }
    let ready = continue_state == ContinueTurnState::Ready;
    let style = if !ready {
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD)
    } else if state.continue_button_hover() {
        theme::rich_style(theme::ACCENT_AMBER).add_modifier(Modifier::BOLD)
    } else {
        theme::rich_style(theme::ACCENT_BLUE).add_modifier(Modifier::BOLD)
    };
    let mut spans: Vec<Span<'static>> = vec![
        Span::raw(indent),
        Span::styled(CONTINUE_BUTTON.to_string(), style),
    ];
    let hint = if ready {
        CONTINUE_SHORTCUT_HINT
    } else {
        CONTINUE_QUEUED_HINT
    };
    if width >= indent_width + button_width + display_width(hint) {
        spans.push(Span::styled(
            hint.to_string(),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let line = Line::from(spans);
    lines.push(if ready {
        DisplayLine::with_hit(line, LineHit::ContinueTurn { index })
    } else {
        DisplayLine::plain(line)
    });
}

/// 思考段：暗背景 + 灰前景 + 斜体（对映 CSS `.reasoning-message`），折叠态只显示最新
/// [`REASONING_TAIL`] 行（对映 `ReasoningDisclosure.COLLAPSED_HEIGHT`），点击切换展开。
///
/// `visible` 是本次渲染该段思考可见的字符数：流式阶段由宿主逐帧推进，好让内容连续
/// 铺开而不是一次蹦出好几行。它只截断**渲染用**的文本，记录与复制仍是完整思考。
fn push_reasoning(
    lines: &mut Vec<DisplayLine>,
    text: &str,
    width: usize,
    index: usize,
    expanded: bool,
    visible: usize,
) {
    // 这条思考没有正文（空串 / 只有空白 / 只有 `"""`、`…` 这类占位标点）时整块不画：
    // 否则屏幕上会留下一条空暗带 + 一行「⋯ 思考」，点开也读不到任何东西。
    if !reasoning_has_content(text) {
        return;
    }
    // 思考块的暗底灰字：必须写成 `on <背景色>`，否则会被当成前景色（暗底暗字）。
    let style = theme::rich_style(&format!(
        "{} on {} italic",
        theme::REASONING_TEXT,
        theme::REASONING_BACKGROUND
    ));
    let body_width = width.saturating_sub(2 * display_width(MESSAGE_PAD)).max(1);
    // 思考正文同样走对映层 Markdown 渲染，只是颜色统一成灰（Python `uniform_gray`）：
    // 取渲染后的纯文本再套思考块的暗底灰字斜体样式，正文里的 `**`/`#` 等标记就会被去掉。
    let shown = truncate_chars(text, visible);
    let body = markdown::uniform_gray_with_width(&latex::latex_to_text(shown), body_width).plain();
    // Markdown 收尾常见一条空行（段落分隔）——留着会在思考块末尾多出一整行空白。
    let wrapped = wrap_display(body.trim_end_matches('\n'), body_width);
    let folded = if expanded {
        0
    } else {
        wrapped.len().saturating_sub(REASONING_TAIL)
    };
    for chunk in &wrapped[folded..] {
        lines.push(DisplayLine::with_hit(
            background_line(chunk, style, width),
            LineHit::Reasoning { index },
        ));
    }
    let hint = match (expanded, folded) {
        (true, _) => format!("⋯ 思考（已展开，共 {} 行）", wrapped.len()),
        (false, 0) => "⋯ 思考".to_string(),
        (false, _) => format!(
            "⋯ 思考已折叠，仅显示最新 {REASONING_TAIL} 行（共 {} 行）",
            wrapped.len()
        ),
    };
    lines.push(DisplayLine::with_hit(
        background_line(&hint, style, width),
        LineHit::Reasoning { index },
    ));
}

/// 思考正文里有没有「真内容」。
///
/// 判据是**有没有字母或数字**（CJK 也算字母），而不是「串是否为空」：有些渠道在思考段
/// 开始/结束时送来一片空白，也有把占位写成 `"""`、`…`、`...` 的——这些画出来只是一条
/// 空暗带加一行「⋯ 思考」，读者既看不到内容，点开也没有东西可展开。
/// 只按标点判空，是因为空白与标点都不承载可读信息，而任何一段真正的思考都至少含一个字。
fn reasoning_has_content(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// 取字符串前 `chars` 个字符；`chars` 不小于全长时原样借用。
fn truncate_chars(text: &str, chars: usize) -> &str {
    match text.char_indices().nth(chars) {
        Some((offset, _)) => &text[..offset],
        None => text,
    }
}

/// 一条铺满整行背景的消息行（思考块用）：左内边距 + 正文 + 右侧补白。
///
/// 背景要铺满整行（对映 CSS `background: $terminal-reasoning-background`），
/// 因此不足整宽的部分用同一样式的空格补齐。
fn background_line(text: &str, style: Style, width: usize) -> Line<'static> {
    let used = display_width(MESSAGE_PAD) + display_width(text);
    let fill = width.saturating_sub(used);
    Line::from(vec![
        Span::styled(MESSAGE_PAD.to_string(), style),
        Span::styled(text.to_string(), style),
        Span::styled(" ".repeat(fill), style),
    ])
}

/// 工具卡（方案 6：无边框，状态只看标题行首的 `●` 色点，正文缩进）。
///
/// 标题行整体交给对映层的 [`tool_diff::tool_disclosure_title`]（工具中文名、参数上下文、
/// 文件增删统计、`· 状态 · 耗时` 尾段），这里只负责消息内边距与宽度截断；
/// 缩略态正文是「首 2 行 + 省略提示行 + 尾 2 行」，提示行是卡片上唯一保留点击交互的正文元素。
fn push_tool(lines: &mut Vec<DisplayLine>, card: &ToolCard, width: usize, state: &AppState) {
    let expanded = state.is_tool_expanded(&card.call_id);
    let result_text = card.body.as_str();
    // 参数来源：还在「模型写参数」的流式阶段用侧信道的容错解析结果（可能是半截 JSON，
    // 但已经到达的 path / command / content 足够把标题与文件预览画出来）；一旦模型写完
    // （`ToolStarted` 把侧信道置为非流式）就用卡片自己的真实参数。
    // 判据必须是侧信道的 `streaming` 标记而不是卡片状态：`ToolStarted` 到达时卡片仍是
    // `Running`，此时真实参数已经在卡片上，继续读侧信道会让「执行中」的卡片显示空参数
    // （anthropic / gemini 协议不发参数增量，侧信道整轮都是空对象），参数要等结果回填
    // 才冒出来。终态同理。
    let streaming = state.streaming_tool(&card.call_id);
    let running = card.status == ToolStatus::Running;
    let arguments = match streaming {
        Some(entry) if entry.streaming => &entry.arguments,
        _ => &card.arguments,
    };
    let title = tool_diff::tool_disclosure_title(
        &card.name,
        arguments,
        status_label(card.status),
        card.live_elapsed_seconds(),
        expanded,
        result_text,
    );
    // 标题超宽时**换行**（不再用省略号截断），续行缩进到参数起始列——也就是
    // `● bash ls -la` 里 `ls` 所在的那一列，参数列表能对齐着读。
    let rows = tool_title_rows(&title, width);
    // 标题行右侧的行内按钮：后台任务卡沿用「立即结束」，其余正在执行且可停止的工具卡
    // 挂「[ 停止 ]」；流式参数卡、审批等待中的调用以及子代理静默批次都不在可停止名单里。
    let monitor = card.monitor_task_id(streaming);
    let stop_button: Option<(&'static str, CardButtonKind)> = if running && monitor.is_some() {
        Some((STOP_BUTTON, CardButtonKind::MonitorStop))
    } else if running && monitor.is_none() && state.is_tool_stoppable(&card.call_id) {
        Some((STOP_TOOL_BUTTON, CardButtonKind::ToolStop))
    } else {
        None
    };
    let button_row = stop_button.and_then(|(label, kind)| {
        card_button_slot(&rows, width, label).map(|(slot, button)| (slot, button, label, kind))
    });
    let hovered = state.stop_button_hover() == Some(card.call_id.as_str());
    for (index, row) in rows.into_iter().enumerate() {
        let hit = LineHit::ToolCard {
            call_id: card.call_id.clone(),
        };
        lines.push(match button_row.filter(|(slot, ..)| *slot == index) {
            Some((_, button, label, kind)) => DisplayLine::with_button(
                attach_card_button(row, button, label, hovered),
                hit,
                button,
                kind,
            ),
            None => DisplayLine::with_hit(row, hit),
        });
    }

    // 压缩提示：灰色一行，画在工具结果上方；**工具调用完成后才显示**（用户要求），
    // 压缩进行中先不打扰。只剩「压缩超时/失败」这一类文案——成功压缩不再往卡片上加计量行，
    // 省下的量由回合末那一行合并提示统一回答。
    if let Some((note, failed)) = streaming.filter(|_| !running).and_then(|entry| {
        entry
            .compression
            .as_deref()
            .map(|note| (note, entry.compression_failed))
    }) {
        // 正常计量提示是灰的；压缩超时/失败用红色，别的错误情况一眼能看到（用户要求）。
        let style = if failed {
            theme::ACCENT_RED
        } else {
            theme::TEXT_MUTED
        };
        let text = StyledText::styled(note, style);
        lines.push(DisplayLine::with_hit(
            message_line(&text, width),
            LineHit::ToolCard {
                call_id: card.call_id.clone(),
            },
        ));
    }

    // 正文统一由对映层生成（Python `tool_disclosure_body`）：文件变更工具从参数
    // 画出 diff 预览（运行中也能看到）、read 与记忆/工作日志工具正文为空、
    // fetcher 只留 URL/状态/标题、其余工具原样输出。
    // 例外是带图片的工具（`read_image` / `windows_screenshot`）：文本载荷对用户没有
    // 展示价值（一份是紧凑 JSON，一份是截图元信息），正文位置让给缩略图。
    if push_image_block(lines, card, width, state) {
        push_subagent_view_button(lines, card, state);
        return;
    }
    let body = tool_diff::tool_disclosure_body(&card.name, arguments, result_text);
    let (head, hidden, tail) = if expanded {
        (body.split_lines(), 0, Vec::new())
    } else {
        collapsed_body(&card.name, &body)
    };
    for line in head {
        for row in tool_body_rows(&line, width, false) {
            lines.push(DisplayLine::with_hit(
                row,
                LineHit::ToolCard {
                    call_id: card.call_id.clone(),
                },
            ));
        }
    }
    if hidden > 0 {
        let hint = TOOL_EXPAND_HINT.replace("{lines}", &hidden.to_string());
        for row in tool_body_rows(&StyledText::styled(&hint, ""), width, true) {
            lines.push(DisplayLine::with_hit(
                row,
                LineHit::ToolHint {
                    call_id: card.call_id.clone(),
                },
            ));
        }
    }
    for line in tail {
        for row in tool_body_rows(&line, width, false) {
            lines.push(DisplayLine::with_hit(
                row,
                LineHit::ToolCard {
                    call_id: card.call_id.clone(),
                },
            ));
        }
    }
    push_subagent_view_button(lines, card, state);
}

/// 子代理调用卡的「查看会话」入口：工具调用正文之后单独一行。
///
/// 灰色按钮，鼠标放上去转淡黄；点击打开这张卡所属批次的上下文窗口。整行仍登记
/// `ToolCard` 命中（点空白处照旧收起卡片），按钮那几格单独标列区间，
/// 悬停与点击因此都只认按钮本身。
fn push_subagent_view_button(lines: &mut Vec<DisplayLine>, card: &ToolCard, state: &AppState) {
    if state.subagent_view_batch(&card.call_id).is_none() {
        return;
    }
    let hovered = state.subagent_view_hover() == Some(card.call_id.as_str());
    let style = if hovered {
        theme::rich_style(theme::ACCENT_AMBER).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD)
    };
    let indent = format!("{MESSAGE_PAD}{TOOL_BODY_INDENT}");
    let column = display_width(&indent) as u16;
    lines.push(DisplayLine::with_button(
        Line::from(vec![
            Span::raw(indent),
            Span::styled(VIEW_SESSION_BUTTON.to_string(), style),
        ]),
        LineHit::ToolCard {
            call_id: card.call_id.clone(),
        },
        (column, display_width(VIEW_SESSION_BUTTON) as u16),
        CardButtonKind::ViewSession,
    ));
}

/// 带图片的工具卡的正文：铺一块图片占位区，并在该区里标出图片块的位置。
///
/// 返回是否接管了正文。接管条件是「这个工具会出示图片」——判定只看工具名与附件是否已注册，
/// **不等图片解码完**：先按最终行数把块占出来，图片到了直接覆盖上去，卡片不会先排一次短的
/// 再把下面的内容挤开。
///
/// 占位行本身是空白（图片不在文本缓冲里），但必须仍带 `OpenImage` 命中：用户点在图片上
/// 是「用系统默认应用打开原图」，不是收起卡片。
fn push_image_block(
    lines: &mut Vec<DisplayLine>,
    card: &ToolCard,
    width: usize,
    state: &AppState,
) -> bool {
    let indent = display_width(MESSAGE_PAD).min(width.saturating_sub(1));
    let Some(rows) = image_rows(state, &card.call_id, width - indent) else {
        return false;
    };
    if !image_preview::has_image_preview(&card.name) {
        return false;
    }
    if rows == 0 {
        // 解码还没完成：先铺一个「正在准备」的提示行，图片到了再换成整块。
        for row in tool_body_rows(
            &StyledText::styled("正在准备图片…", theme::TEXT_MUTED),
            width,
            false,
        ) {
            lines.push(DisplayLine::with_hit(
                row,
                LineHit::ToolCard {
                    call_id: card.call_id.clone(),
                },
            ));
        }
        return true;
    }
    for offset in 0..rows {
        let mut row = DisplayLine::image_placeholder(&card.call_id, offset);
        row.content_start = indent as u16;
        lines.push(row);
    }
    true
}

/// 消息内边距 + 一行富文本（工具卡标题用；样式由对映层的拼装结果给出）。
/// 工具卡标题的显示行：超宽时换行，续行缩进到参数起始列。
///
/// 参数起始列从标题的富文本片段推出来：对映层拼的是 `● `（状态点）+ 工具名 + ` 参数…`
/// （TEXT_MUTED 一段），所以「以空格开头的第一个片段」就是参数段的起点，它的列号再加 1
/// （那个空格）就是续行该对齐的位置；推不出来时退化成只缩进状态点之后的宽度，
/// 保证续行仍然比首行更靠里。
fn tool_title_rows(title: &StyledText, width: usize) -> Vec<Line<'static>> {
    let pad = MESSAGE_PAD;
    let pad_width = display_width(pad);
    let budget = width.saturating_sub(pad_width).max(1);
    let hang = title_hang(title).min(budget / 2);
    let rest = budget.saturating_sub(hang).max(1);
    let spans = title.to_spans();
    let rows = wrap_spans(&spans, budget, rest);
    let mut out = Vec::with_capacity(rows.len());
    for (index, row) in rows.into_iter().enumerate() {
        let mut spans: Vec<Span<'static>> = vec![Span::raw(pad.to_string())];
        if index > 0 && hang > 0 {
            spans.push(Span::raw(" ".repeat(hang)));
        }
        spans.extend(row.spans);
        out.push(Line::from(spans));
    }
    out
}

/// 标题行右侧按钮该落在哪一行、占哪几列；窗口太窄放不下时返回 `None`。
///
/// 按钮贴右缘（宽度已扣掉滚动条），选**最后一行**标题：多行标题时按钮落在最下面那行，
/// 不会把首行的工具名挤掉。左侧内容不足留一格间隙时同样放弃——宁可没有按钮，
/// 也不让它压着标题文字。
fn card_button_slot(
    rows: &[Line<'static>],
    width: usize,
    label: &str,
) -> Option<(usize, (u16, u16))> {
    let button_width = display_width(label);
    if width <= button_width + STOP_BUTTON_GAP {
        return None;
    }
    let index = rows.len().checked_sub(1)?;
    let used = display_width(&text_of_line(&rows[index]));
    if used + STOP_BUTTON_GAP + button_width > width {
        return None;
    }
    let column = width - button_width;
    Some((index, (column as u16, button_width as u16)))
}

/// 把按钮贴到行右缘：补足到按钮起始列，再画按钮本身。
///
/// 未悬停时灰色，鼠标放上去转淡黄（与 `[ ESC ]` 一致）。
fn attach_card_button(
    row: Line<'static>,
    button: (u16, u16),
    label: &str,
    hovered: bool,
) -> Line<'static> {
    let style = if hovered {
        theme::rich_style(theme::ACCENT_AMBER).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD)
    };
    let mut spans: Vec<Span<'static>> = row.spans;
    let used = display_width(&text_of_line(&Line::from(spans.clone())));
    let pad = usize::from(button.0)
        .saturating_sub(used)
        .max(STOP_BUTTON_GAP);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled(label.to_string(), style));
    Line::from(spans)
}

/// 一行的纯文本（只用于量显示宽度）。
fn text_of_line(line: &Line<'static>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// 标题里参数段的起始列（`● bash ls -la` 里 `ls` 的列号）。
fn title_hang(title: &StyledText) -> usize {
    let spans = title.spans();
    let mut column = 0usize;
    for (index, span) in spans.iter().enumerate() {
        if index > 0 && span.text.starts_with(' ') {
            return column + 1;
        }
        column += display_width(&span.text);
    }
    spans
        .first()
        .map(|span| display_width(&span.text))
        .unwrap_or(0)
}

fn message_line(text: &StyledText, width: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![Span::raw(MESSAGE_PAD.to_string())];
    spans.extend(truncate_styled(
        text,
        width.saturating_sub(display_width(MESSAGE_PAD)),
    ));
    Line::from(spans)
}

/// 工具卡正文的显示行：消息内边距 + `BODY_INDENT` 缩进（空行不加缩进），超宽时
/// 按显示宽度软折行。
///
/// 折行对映 Textual `Static` 的默认 `text-wrap`：正文只做 160 字预截断
/// （`_clip_line`），剩下的由组件按终端宽度折，而不是在这里加省略号。**续行保持同样的
/// 结构缩进**（用户要求）：带旁注行号的正文折行后若续行落回行首，文字会跑到行号左边、
/// 看着像溢出了卡片；续行补一段与首行前缀等宽的空白，正文因此始终对齐在行号右边。
///
/// 提示行按 CSS `ToolDisclosure > .tool-disclosure-hint { color: $terminal-text-gray;
/// text-style: underline italic }` 加下划线斜体，缩进本身不画下划线（与 Python 一致）。
fn tool_body_rows(line: &StyledText, width: usize, hint: bool) -> Vec<Line<'static>> {
    let indent = format!("{MESSAGE_PAD}{TOOL_BODY_INDENT}");
    let base = theme::rich_style(theme::TOOL_TEXT);
    let blank = line.is_blank();
    // 对映 `_indent_body_lines`：只给非空行加缩进。
    let indent_style = if hint {
        base.add_modifier(Modifier::ITALIC)
    } else {
        base
    };
    let content: Vec<Span<'static>> = if hint {
        let style = base.add_modifier(Modifier::ITALIC | Modifier::UNDERLINED);
        vec![Span::styled(line.plain(), style)]
    } else {
        // 正文样式由对映层给出（文件变更预览的 +/− 着色就在里面），不再覆盖。
        line.to_spans()
    };
    // 旁注行号与标记不参与折行预算：它们只在首行出现，正文按剩余宽度排字。
    let (gutter, rest) = if blank {
        (Vec::new(), content)
    } else {
        match split_gutter_prefix(&content) {
            Some((gutter, rest)) => (gutter, rest),
            None => (Vec::new(), content),
        }
    };
    let gutter_width: usize = gutter
        .iter()
        .map(|span| display_width(span.content.as_ref()))
        .sum();
    let prefix_width = if blank {
        0
    } else {
        display_width(&indent) + gutter_width
    };
    let budget = width.saturating_sub(prefix_width).max(1);
    wrap_spans(&rest, budget, budget)
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            if !blank && index == 0 {
                spans.push(Span::styled(indent.clone(), indent_style));
                spans.extend(gutter.iter().cloned());
            } else if !blank {
                // 续行留出与首行前缀等宽的空白：正文对齐在行号右边，不落回行首。
                spans.push(Span::raw(" ".repeat(prefix_width)));
            }
            spans.extend(row.spans);
            Line::from(spans)
        })
        .collect()
}

/// 从一行正文里拆出「旁注行号 + 标记」前缀（`   1 │ + `），返回（前缀，正文）。
///
/// 只认 [`crate::ui::fullscreen::rendering::tool_diff`] 的预览行：行号段以 `│ ` 收尾，
/// 紧跟 `+ ` / `- ` / `  ` 之一。普通输出行不做拆分，由缩进兜底。
fn split_gutter_prefix(
    spans: &[Span<'static>],
) -> Option<(Vec<Span<'static>>, Vec<Span<'static>>)> {
    static GUTTER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let number = spans.first()?;
    let pattern =
        GUTTER_RE.get_or_init(|| regex::Regex::new(r"^\s*\d+ │ $").expect("旁注行号正则"));
    if !pattern.is_match(number.content.as_ref()) {
        return None;
    }
    let marker = spans.get(1)?;
    if !matches!(marker.content.as_ref(), "+ " | "- " | "  ") {
        return None;
    }
    Some((spans[..2].to_vec(), spans[2..].to_vec()))
}

/// 折行结果：一行 ratatui 分段 + 落在这一行上的链接区间（列号相对行首）。
struct WrappedMarkdownRow {
    spans: Vec<Span<'static>>,
    links: Vec<LinkSpan>,
}

/// 按显示宽度把一行富文本拆成多行，同时把链接文字切成按行的链接区间。
///
/// 链接文字跨行时每一行各自带一份目标，同一行内被硬断开的链接也只保留仍在行内的列区间。
fn wrap_markdown_line(line: &StyledText, first: usize, rest: usize) -> Vec<WrappedMarkdownRow> {
    let mut rows: Vec<WrappedMarkdownRow> = vec![WrappedMarkdownRow {
        spans: Vec::new(),
        links: Vec::new(),
    }];
    let mut used = 0usize;
    let mut active_link: Option<(usize, usize, String)> = None;
    let flush_link = |row: &mut WrappedMarkdownRow, active: &mut Option<(usize, usize, String)>| {
        if let Some((start, width, url)) = active.take() {
            if width > 0 {
                row.links.push(LinkSpan { start, width, url });
            }
        }
    };
    for span in line.spans() {
        let style = if span.style.is_empty() {
            theme::rich_style(line.base_style())
        } else {
            theme::rich_style(&span.style)
        };
        let mut chunk = String::new();
        for ch in span.text.chars() {
            let budget = if rows.len() == 1 { first } else { rest };
            let cell = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cell > budget && used > 0 {
                let row = rows.last_mut().expect("至少有一行");
                if !chunk.is_empty() {
                    row.spans
                        .push(Span::styled(std::mem::take(&mut chunk), style));
                }
                flush_link(row, &mut active_link);
                rows.push(WrappedMarkdownRow {
                    spans: Vec::new(),
                    links: Vec::new(),
                });
                used = 0;
            }
            let column = used;
            chunk.push(ch);
            used += cell;
            let row = rows.last_mut().expect("至少有一行");
            match span.link.as_deref() {
                Some(url) if !url.is_empty() => {
                    let same = active_link
                        .as_ref()
                        .is_some_and(|(_, _, active_url)| active_url == url);
                    if same {
                        if let Some((_, width, _)) = active_link.as_mut() {
                            *width += cell;
                        }
                    } else {
                        flush_link(row, &mut active_link);
                        active_link = Some((column, cell, url.to_string()));
                    }
                }
                _ => flush_link(row, &mut active_link),
            }
        }
        if !chunk.is_empty() {
            let row = rows.last_mut().expect("至少有一行");
            row.spans.push(Span::styled(chunk, style));
        }
    }
    let row = rows.last_mut().expect("至少有一行");
    flush_link(row, &mut active_link);
    rows
}

/// 按显示宽度把一行富文本拆成多行：首行预算 `first`（扣掉缩进），续行预算 `rest`。
fn wrap_spans(spans: &[Span<'static>], first: usize, rest: usize) -> Vec<Line<'static>> {
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0usize;
    for span in spans {
        let mut chunk = String::new();
        for ch in span.content.chars() {
            let budget = if rows.len() == 1 { first } else { rest };
            let cell = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cell > budget && used > 0 {
                if !chunk.is_empty() {
                    if let Some(row) = rows.last_mut() {
                        row.push(Span::styled(std::mem::take(&mut chunk), span.style));
                    }
                }
                rows.push(Vec::new());
                used = 0;
            }
            chunk.push(ch);
            used += cell;
        }
        if !chunk.is_empty() {
            if let Some(row) = rows.last_mut() {
                row.push(Span::styled(chunk, span.style));
            }
        }
    }
    rows.into_iter().map(Line::from).collect()
}

/// 工具卡状态 → Python 的状态文案（对映 `format_tool_status` 的值域）。
fn status_label(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Running => "调用中",
        ToolStatus::Ok => "成功",
        ToolStatus::Failed => "失败",
        ToolStatus::Denied => "已取消",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::ApprovalMode;
    use crate::state::AppState;
    use serde_json::json;
    use std::time::Instant;

    fn text_of(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.to_string())
            .collect()
    }

    fn texts(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(text_of).collect()
    }

    fn plain(display: &[DisplayLine]) -> Vec<String> {
        display.iter().map(|line| text_of(&line.line)).collect()
    }

    /// 把一段带 Markdown/LaTeX 的助手正文喂进状态机，再取实际显示行。
    fn assistant_lines(markdown: &str) -> (AppState, Vec<DisplayLine>) {
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
        state.apply(
            &omnicrawl_ipc::HostEvent::Delta(omnicrawl_ipc::bridge::TextPayload {
                text: markdown.to_string(),
            }),
            Instant::now(),
        );
        let lines = display_lines(&state, 60);
        // 断言只看记录流（跳过显示流最上面的欢迎块）。
        let lines = lines[welcome_block_len(&state)..].to_vec();
        (state, lines)
    }

    #[test]
    fn a_long_single_record_is_shown_in_full() {
        // 单条记录的正文不再按行数截断：几千行的正文也要从头到尾完整显示。
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        let body: String = (0..3000)
            .map(|index| format!("第{index}段正文内容\n\n"))
            .collect::<String>()
            + "结尾巴标记";
        state.records.push(Record::Assistant(body));
        state.touch_conversation();
        let lines = record_lines(&state, 0, 60);
        assert!(
            lines.len() > 3000,
            "单条超长正文应完整铺开，实际 {} 行",
            lines.len()
        );
        let rendered = plain(&lines);
        assert!(
            !rendered.iter().any(|line| line.contains("本条过长")),
            "不应再出现单条记录截断提示"
        );
        assert!(
            rendered.iter().any(|line| line.contains("结尾巴标记")),
            "正文最后一段也必须显示出来"
        );
    }

    #[test]
    fn a_huge_assistant_body_is_rendered_in_full() {
        // 正文不再按字符数预截断：超过旧上限的长文也要完整参与 Markdown/LaTeX 渲染。
        let mut body = "a".repeat(1_000_100);
        body.push_str("END_MARKER");
        let mut lines: Vec<DisplayLine> = Vec::new();
        push_assistant(&mut lines, &body, 60);
        let rendered: String = plain(&lines)
            .iter()
            .map(|line| line.trim_start_matches(MESSAGE_PAD))
            .collect();
        assert_eq!(rendered.len(), ASSISTANT_PREFIX.len() + body.len());
        assert!(rendered.strip_prefix(ASSISTANT_PREFIX) == Some(body.as_str()));
    }

    #[test]
    fn truncate_styled_keeps_only_what_fits() {
        // 只为一屏宽的数字符：超长输入不再被整段摊平成 Vec。
        let long = StyledText::styled(&"中".repeat(200_000), "");
        let spans = truncate_styled(&long, 10);
        let total: usize = spans
            .iter()
            .map(|span| display_width(span.content.as_ref()))
            .sum();
        // 预算 9 列留给正文，CJK 占 2 列，只能放 4 个字；省略号再占 1 列。
        assert_eq!(total, 9, "截断后不超过预算加省略号");
        assert!(spans.last().is_some_and(|span| span.content.ends_with('…')));
        assert_eq!(spans[0].content.as_ref(), "中".repeat(4).as_str());
    }

    #[test]
    fn status_line_is_white_with_a_grey_esc() {
        // 用户要求：状态右移一位、状态文字白色、只有 `[ ESC ]` 灰色；渲染登记它的格子。
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
        let status = runtime_status(&state, 60).expect("运行中应当有状态行");
        assert_eq!(
            status.spans.first().map(|span| span.content.as_ref()),
            Some(" ")
        );
        let text_span = &status.spans[1];
        assert_eq!(text_span.style.fg, Some(Color::White), "状态文字要白色");
        let last = status.spans.last().expect("要有 ESC 提示");
        assert_eq!(last.content.as_ref(), "[ ESC ]");
        assert_eq!(last.style.fg, Some(Color::DarkGray), "只有 ESC 是灰色");
        let (offset, width) = status.esc.expect("运行中要登记 ESC 位置");
        assert_eq!(width as usize, display_width("[ ESC ]"));
        // 右移一位 + spinner 两格 + 「正在调用」八列 + 一个空格 = 12 列。
        assert_eq!(offset as usize, 1 + 2 + display_width("正在调用") + 1);

        // 悬停时转黄色。
        state.runtime_esc_hover = true;
        let hovered = runtime_status(&state, 60).expect("运行中应当有状态行");
        assert_eq!(
            hovered.spans.last().map(|span| span.style.fg),
            Some(Some(Color::Yellow)),
            "悬停时 ESC 要变黄"
        );
    }

    #[test]
    fn assistant_table_renders_as_aligned_columns_within_the_width() {
        // 表格以前被压成一串文本（`Tag::Table` 没分支），在终端里完全读不出列关系。
        let (_state, display) =
            assistant_lines("| 名称 | 数量 |\n| --- | --- |\n| 苹果 | 12 |\n| 香蕉 | 3 |");
        let rendered = plain(&display);
        let table: Vec<&String> = rendered
            .iter()
            .filter(|line| line.contains('│') || line.contains('─'))
            .collect();
        assert!(!table.is_empty(), "表格应画出列分隔：{rendered:?}");
        // 记录流里每行都不超过消息宽度（60 列），否则终端会自己折，列对齐全乱；欢迎块单独画。
        assert!(
            rendered
                .iter()
                .skip(welcome_block_len(&_state))
                .all(|line| display_width(line) <= 60),
            "表格行不得超出消息宽度：{rendered:?}"
        );
        let data: Vec<&&String> = table
            .iter()
            .filter(|line| line.contains("苹果") || line.contains("香蕉"))
            .collect();
        assert_eq!(data.len(), 2, "两行数据都要在：{rendered:?}");
        assert!(table[0].starts_with(" ◇ ┌"), "{table:?}");
        assert!(table.last().unwrap().starts_with("   └"), "{table:?}");
        assert!(table.iter().all(|line| display_width(line) == display_width(table[0])), "{table:?}");
    }

    #[test]
    fn table_indent_stays_with_the_leading_table() {
        let table = "| 项目 | 说明 |\n| --- | --- |\n| 甲 | 乙 |";
        let (_, display) = assistant_lines(&format!("{table}\n\n正文\n\n{table}"));
        let lines = plain(&display);
        assert!(lines.iter().any(|line| line == " 正文"), "{lines:?}");
        assert!(lines.iter().any(|line| line.starts_with(" ┌")), "{lines:?}");
        assert!(lines.iter().any(|line| line.starts_with(" └")), "{lines:?}");
    }

    #[test]
    fn assistant_list_continuation_keeps_the_hanging_indent() {
        // 长列表项折行后要停在圆点右边，不能落回行首。
        let item = format!("- {}", "很长的条目内容".repeat(8));
        let (_state, display) = assistant_lines(&item);
        let rendered = plain(&display);
        let body: Vec<&String> = rendered
            .iter()
            .filter(|line| line.contains("很长的条目内容") || line.contains('•'))
            .collect();
        assert!(body.len() > 1, "长条目应折成多行：{rendered:?}");
        assert!(body[0].contains('•'), "首行带圆点：{body:?}");
        // 续行 = 1 格内边距 + 2 格悬挂缩进（与圆点同宽），落点是 3 个空格。
        assert!(
            body[1].starts_with("   "),
            "续行应缩进到圆点右边（1 格内边距 + 2 格缩进）：{body:?}"
        );
        // 折行后的任何记录行都不能超出消息宽度（欢迎块不属于正文）。
        assert!(
            rendered
                .iter()
                .skip(welcome_block_len(&_state))
                .all(|line| display_width(line) <= 60),
            "列表折行后不得超宽：{rendered:?}"
        );
    }

    #[test]
    fn assistant_rule_spans_the_message_width() {
        let (_state, display) = assistant_lines("上面\n\n---\n\n下面");
        let rendered = plain(&display);
        let rule = rendered
            .iter()
            .find(|line| line.contains('─') && !line.contains('上') && !line.contains('下'))
            .expect("分隔线应被渲染");
        let columns = display_width(rule.trim());
        // 消息宽 60：扣掉一格内边距与首行的 `◇ ` 前缀，分隔线铺满剩下的 57 列。
        assert_eq!(columns, 57, "分隔线应铺满正文宽度：{rule:?}");
        assert!(
            rendered
                .iter()
                .skip(welcome_block_len(&_state))
                .all(|line| display_width(line) <= 60),
            "任何记录行都不得超出消息宽度：{rendered:?}"
        );
    }

    #[test]
    fn assistant_table_never_overflows_the_message_width() {
        // 表格按列宽排好后不能再被渲染层折一次，否则列关系会被折断。
        for width in [40u16, 60, 100] {
            let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
            state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
            state.apply(
                &omnicrawl_ipc::HostEvent::Delta(omnicrawl_ipc::bridge::TextPayload {
                    text: "| 名称 | 说明 |\n| --- | --- |\n| 甲 | 一段很长的说明文字需要被处理 |"
                        .to_string(),
                }),
                Instant::now(),
            );
            let rendered = plain(&display_lines(&state, width));
            assert!(
                rendered
                    .iter()
                    .skip(welcome_block_len(&state))
                    .all(|line| display_width(line) <= usize::from(width)),
                "{width} 列下表格行溢出：{rendered:?}"
            );
        }
    }

    #[test]
    fn assistant_markdown_links_keep_their_targets_for_clicking() {
        let (_state, display) = assistant_lines("查看 [GitHub Actions 记录](https://example.com/actions)\n");
        let body: Vec<&DisplayLine> = display
            .iter()
            .filter(|line| line.links.iter().any(|link| link.url == "https://example.com/actions"))
            .collect();
        assert_eq!(body.len(), 1, "链接文字应只落在一行上：{:?}", plain(&display));
        let line = body[0];
        let link = &line.links[0];
        assert_eq!(link.start, 8, "缩进 + `◇ ` + `查看 ` 共 8 列：{:?}", line.links);
        assert_eq!(
            link.width,
            display_width("GitHub Actions 记录"),
            "链接宽度应覆盖完整链接文字：{:?}",
            line.links
        );
        let text = text_of(&line.line);
        assert!(text.contains("GitHub Actions 记录"), "{text:?}");
        assert!(!text.contains("https://"), "屏幕只显示链接文字，不显示目标地址：{text:?}");
    }

    #[test]
    fn wrapped_markdown_links_are_split_per_row() {
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        let label = "这是一个会跨行折开的很长链接文字";
        state.records.push(Record::Assistant(format!(
            "[{label}](https://example.com/very/long)\n"
        )));
        state.touch_conversation();
        let display = display_lines(&state, 20);
        let links: Vec<&LinkSpan> = display
            .iter()
            .flat_map(|line| line.links.iter())
            .collect();
        assert!(links.len() >= 2, "长链接应被折到多行：{links:?}");
        assert!(links.iter().all(|link| link.url == "https://example.com/very/long"));
        assert!(links.iter().all(|link| link.width > 0));
        let covered: usize = links.iter().map(|link| link.width).sum();
        assert_eq!(covered, display_width(label), "各行链接宽度之和应覆盖完整链接文字：{links:?}");
    }

    #[test]
    fn assistant_body_renders_markdown_and_latex() {
        let (_state, display) =
            assistant_lines("# 标题\n\n普通 **加粗** 与 `code`，还有 $E=mc^2$。\n");
        let rendered = plain(&display);
        let joined = rendered.join("\n");
        assert!(
            joined.contains("◇ 标题"),
            "首行标题要带前缀且去掉 `#`：{rendered:?}"
        );
        assert!(!joined.contains("**"), "加粗标记应被渲染掉：{rendered:?}");
        assert!(
            joined.contains("E=mc²"),
            "LaTeX 应归一成 Unicode：{rendered:?}"
        );
        assert!(joined.contains("code"), "行内代码正文保留：{rendered:?}");
        // 真的套上了样式（不是只把标记删掉）。
        assert!(
            display.iter().any(|line| line
                .line
                .spans
                .iter()
                .any(|span| span.style.add_modifier.contains(Modifier::BOLD))),
            "标题/加粗应带 BOLD：{rendered:?}"
        );
        assert!(
            display.iter().any(|line| line
                .line
                .spans
                .iter()
                .any(|span| span.style.fg == Some(Color::Cyan))),
            "行内代码应是青字：{rendered:?}"
        );
    }

    #[test]
    fn streaming_deltas_accumulate_into_one_assistant_record() {
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
        let now = Instant::now();
        for chunk in ["第一段", "第二段", "第三段"] {
            state.apply(
                &omnicrawl_ipc::HostEvent::Delta(omnicrawl_ipc::bridge::TextPayload {
                    text: chunk.to_string(),
                }),
                now,
            );
            // 每收到一片就能看到已到达的内容（逐片渲染，不是攒到回合结束）。
            let rendered = plain(&display_lines(&state, 60));
            assert!(
                rendered.iter().any(|line| line.contains(chunk)),
                "分片 {chunk} 应在到达当帧就上屏：{rendered:?}"
            );
        }
        let bodies: Vec<&String> = state
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Assistant(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(bodies.len(), 1, "同一回合的正文应累加到一条记录");
        assert_eq!(bodies[0], "第一段第二段第三段");
    }

    #[test]
    fn slice_columns_counts_display_width_for_cjk() {
        let line = Line::from(vec![Span::raw("中文abc")]);
        // '中' 占列 0-1、'文' 2-3、'a' 4：取 0..4 → 两个汉字
        assert_eq!(slice_columns(&line, 0, 4), "中文");
        assert_eq!(slice_columns(&line, 4, usize::MAX), "abc");
        assert_eq!(slice_columns(&line, 2, 4), "文");
    }

    #[test]
    fn selection_text_joins_lines_and_stops_at_the_last_column() {
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
        state.apply(
            &omnicrawl_ipc::HostEvent::Delta(omnicrawl_ipc::bridge::TextPayload {
                // 空行分段：Markdown 会把段内单换行当软换行合并成空格（与 Rich 一致）。
                text: "第一行\n\n第二行\n\n第三行".to_string(),
            }),
            Instant::now(),
        );
        // 跨行选区：从「第一行」所在显示行的行首到「第三行」所在行的行尾
        // （前面还有用户消息的标签行与正文行，所以按内容定位而不是写死下标）。
        let shown = plain(&display_lines(&state, 40));
        let start = shown
            .iter()
            .position(|line| line.contains("第一行"))
            .expect("应有第一行");
        let end = shown
            .iter()
            .position(|line| line.contains("第三行"))
            .expect("应有第三行");
        state.begin_selection(start, 0);
        state.extend_selection(end, 99);
        let text = selection_text(&state, 40).expect("跨行选区应抽出文本");
        assert!(text.contains("第一行"), "{text:?}");
        assert!(text.contains("第二行"), "{text:?}");
        assert!(text.contains("第三行"), "{text:?}");
        assert_eq!(text.lines().count(), 3, "{text:?}");
        // 只按了一下没拖动：不产出文本（也就不会往剪切板写空内容）。
        state.clear_selection();
        state.begin_selection(1, 3);
        assert!(selection_text(&state, 40).is_none());
    }

    #[test]
    fn highlight_marks_only_the_selected_columns() {
        let line = Line::from(vec![Span::raw("abcdef")]);
        let marked = highlight_columns(line, 2, 4);
        let reversed: String = marked
            .spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .map(|span| span.content.to_string())
            .collect();
        assert_eq!(reversed, "cd");
        // 空区间原样返回（不拆 span）。
        let same = highlight_columns(Line::from(vec![Span::raw("abc")]), 3, 3);
        assert_eq!(same.spans.len(), 1);
        assert_eq!(same.spans[0].content.to_string(), "abc");
        assert!(!same.spans[0]
            .style
            .add_modifier
            .contains(Modifier::REVERSED));
    }

    /// 起一个带正文的工具卡（`read` 之外的工具才有正文）。
    fn state_with_tool(ok: bool, body_lines: usize) -> AppState {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn(
            "t1".to_string(),
            "跑工具".to_string(),
            Vec::new(),
            Vec::new(),
        );
        let now = Instant::now();
        let call = omnicrawl_core::ToolCall {
            name: "bash".to_string(),
            arguments: serde_json::json!({"command": "pytest -q"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            id: "c1".to_string(),
            function_name: "bash".to_string(),
        };
        state.apply(
            &omnicrawl_ipc::bridge::HostEvent::ToolStarted(
                omnicrawl_ipc::bridge::ToolStartedPayload {
                    step: 1,
                    call: call.clone(),
                },
            ),
            now,
        );
        state.apply(
            &omnicrawl_ipc::bridge::HostEvent::ToolFinished(
                omnicrawl_ipc::bridge::ToolEventPayload {
                    call,
                    result: omnicrawl_core::ToolResult {
                        ok,
                        output: (1..=body_lines)
                            .map(|index| format!("行{index}\n"))
                            .collect(),
                        full_output: String::new(),
                        error_code: None,
                        retryable: false,
                    },
                },
            ),
            now + std::time::Duration::from_millis(1500),
        );
        state
    }

    #[test]
    fn monitor_card_shows_a_grey_stop_button_that_turns_amber_on_hover() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.push_monitor_batch(
            "m1",
            "running",
            "Monitor · m1 · running\n[stdout] ready".to_string(),
        );
        let display = display_lines(&state, 60);
        let row = display
            .iter()
            .find(|line| line.button.is_some())
            .expect("运行中的后台任务卡要有「立即结束」按钮");
        let text = text_of(&row.line);
        assert!(text.ends_with("[立即结束]"), "按钮贴在行右缘：{text:?}");
        assert_eq!(text, text.trim_end(), "按钮右边不该挂空格：{text:?}");
        let button_span = row.line.spans.last().expect("按钮是最后一个 span");
        assert_eq!(
            button_span.style.fg,
            Some(Color::DarkGray),
            "未悬停时按钮是灰色"
        );
        // 整行仍是卡片命中（点标题照旧收起），按钮的列区间单独登记。
        assert_eq!(
            row.hit,
            Some(LineHit::ToolCard {
                call_id: "monitor:m1".to_string()
            })
        );

        // 悬停：同一张卡的按钮转淡黄。
        state.set_stop_button_hover(Some("monitor:m1".to_string()));
        let hovered = display_lines(&state, 60);
        let row = hovered
            .iter()
            .find(|line| line.button.is_some())
            .expect("按钮还在");
        assert_eq!(
            row.line.spans.last().map(|span| span.style.fg),
            Some(Some(Color::Yellow)),
            "悬停时按钮要变黄"
        );
    }

    #[test]
    fn stop_button_only_belongs_to_running_monitor_cards() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        // 跑完的后台任务卡不再有按钮。
        state.push_monitor_batch("m1", "completed", "Monitor · m1 · completed".to_string());
        assert!(
            display_lines(&state, 60)
                .iter()
                .all(|line| line.button.is_none()),
            "终态的后台任务卡不该留按钮"
        );

        // 普通工具卡也没有按钮。
        let state = state_with_tool(true, 3);
        assert!(
            display_lines(&state, 60)
                .iter()
                .all(|line| line.button.is_none()),
            "普通工具卡不该有「立即结束」按钮"
        );
    }

    #[test]
    fn stop_button_is_dropped_when_the_row_is_too_narrow() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.push_monitor_batch(
            "m1",
            "running",
            "Monitor · m1 · running\n[stdout] ready".to_string(),
        );
        // 窗口窄到放不下标题 + 间隙 + 按钮：宁可不画，也不压着标题文字。
        assert!(
            display_lines(&state, 12)
                .iter()
                .all(|line| line.button.is_none()),
            "太窄时不该画按钮"
        );
        assert!(
            display_lines(&state, 60)
                .iter()
                .any(|line| line.button.is_some()),
            "够宽时要画出来"
        );
    }

    #[test]
    fn stop_button_columns_match_the_rendered_button_span() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.push_monitor_batch(
            "m1",
            "running",
            "Monitor · m1 · running\n[stdout] ready".to_string(),
        );
        let area = Rect::new(0, 0, 60, 20);
        let text = text_area(area);
        let display = display_lines(&state, text.width);

        // 渲染出的按钮起始列（相对行首），由 span 宽度累加得出。
        let (row_index, (hit_start, rendered_start)) = display
            .iter()
            .enumerate()
            .find_map(|(index, line)| {
                line.button.map(|(start, _)| {
                    let mut column = 0usize;
                    for span in line.line.spans.iter().take(line.line.spans.len() - 1) {
                        column += display_width(span.content.as_ref());
                    }
                    (index, (start, column as u16))
                })
            })
            .expect("运行中的后台任务卡要有按钮");

        // 命中判定用的列区间必须与真正画出来的位置一致，否则悬停与点击都会偏。
        let hit_box =
            card_button_columns(&state, area, 0, row_index).expect("同一行要能取到按钮列区间");
        assert_eq!(
            hit_box.0, rendered_start,
            "命中区间的起始列必须等于按钮实际起始列"
        );
        assert_eq!(hit_box.0, hit_start, "登记值与渲染值也必须一致");
        let button_width = display_width("[立即结束]") as u16;
        assert_eq!(hit_box.1, button_width, "区间宽度必须等于按钮显示宽度");
    }

    /// 真实 `monitor` 工具卡（`call_id` 是内核 id、任务 id 在参数里）同样要画按钮，
    /// 并登记命中区间——否则按钮画得出来却既不亮也点不动。
    #[test]
    fn monitor_tool_call_card_gets_a_clickable_stop_button() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn(
            "t1".to_string(),
            "等后台任务".to_string(),
            Vec::new(),
            Vec::new(),
        );
        let call = omnicrawl_core::ToolCall {
            name: "monitor".to_string(),
            arguments: serde_json::json!({
                "action": "poll",
                "monitor_id": "monitor-3d74984d0f37",
                "wait_seconds": 60
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
            id: "call_9".to_string(),
            function_name: "monitor".to_string(),
        };
        let now = Instant::now();
        state.apply(
            &omnicrawl_ipc::bridge::HostEvent::ToolStarted(
                omnicrawl_ipc::bridge::ToolStartedPayload {
                    step: 1,
                    call: call.clone(),
                },
            ),
            now,
        );

        let display = display_lines(&state, 100);
        let row = display
            .iter()
            .find(|line| line.button.is_some())
            .expect("运行中的 monitor 工具卡要有「立即结束」按钮");
        assert!(text_of(&row.line).ends_with("[立即结束]"));
        // 命中区间与按钮实际列一致，悬停与点击才有落点。
        let area = Rect::new(0, 0, 100, 20);
        let (index, _) = display
            .iter()
            .enumerate()
            .find_map(|(index, line)| line.button.map(|_| (index, ())))
            .expect("按钮行");
        let hit_box = card_button_columns(&state, area, 0, index).expect("按钮列区间");
        assert_eq!(hit_box.1, display_width("[立即结束]") as u16);

        // 按钮归属的任务 id 由参数决定，供点击时打断对应的等待。
        assert_eq!(
            state.monitor_task_id("call_9").as_deref(),
            Some("monitor-3d74984d0f37")
        );
    }

    #[test]
    fn failed_turn_shows_a_retry_button_that_turns_amber_on_hover() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), "你好".to_string(), Vec::new(), Vec::new());
        state.fail_turn_with("上游错误已达到本回合自动重试上限".to_string(), true);

        let display = display_lines(&state, 60);
        let row = display
            .iter()
            .find(|line| matches!(line.hit, Some(LineHit::RetryTurn { .. })))
            .expect("可重试的失败提示要有「重试」按钮");
        assert!(
            text_of(&row.line).contains("[ 重试 ]"),
            "{:?}",
            text_of(&row.line)
        );
        assert_eq!(
            row.line.spans.last().map(|span| span.style.fg),
            Some(Some(Color::Blue)),
            "未悬停时按钮是蓝色"
        );

        let index = match &row.hit {
            Some(LineHit::RetryTurn { index }) => *index,
            other => panic!("命中应是重试按钮：{other:?}"),
        };
        state.set_retry_button_hover(Some(index));
        let hovered = display_lines(&state, 60);
        let row = hovered
            .iter()
            .find(|line| matches!(line.hit, Some(LineHit::RetryTurn { .. })))
            .expect("按钮还在");
        assert_eq!(
            row.line.spans.last().map(|span| span.style.fg),
            Some(Some(Color::Yellow)),
            "悬停时按钮要变黄"
        );
    }

    /// 「重试」是整行可点的按钮：命中登记在 `hit` 上，**不**占用工具卡按钮的 `button` 字段。
    ///
    /// 回归的对象：它曾与工具卡标题行的行内按钮共用 `button`，而 `on_card_button` 一旦命中
    /// 就跳过重试按钮的悬停与点击分派——按钮画出来却点不动、悬停也不变色。
    #[test]
    fn retry_button_does_not_take_the_tool_card_button_slot() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), "你好".to_string(), Vec::new(), Vec::new());
        state.fail_turn_with("上游错误已达到本回合自动重试上限".to_string(), true);

        let row = display_lines(&state, 60)
            .into_iter()
            .find(|line| matches!(line.hit, Some(LineHit::RetryTurn { .. })))
            .expect("可重试的失败提示要有「重试」按钮");
        assert!(
            row.button.is_none(),
            "重试按钮不能占工具卡的 button 列区间，否则会被 on_card_button 抢先吞掉"
        );
    }

    #[test]
    fn non_retryable_failure_has_no_retry_button() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), "你好".to_string(), Vec::new(), Vec::new());
        state.set_status(Some("请求失败，正在自动重试（第4次）".to_string()));
        state.fail_turn("已取消当前回合。".to_string());
        // 修复点：重试耗尽后状态行必须复位，不能停在「正在自动重试」。
        assert_eq!(state.status, None, "失败收尾要清掉重试中的状态行");
        assert!(!state.turn.is_running(), "失败收尾要退出运行态");
        assert!(
            display_lines(&state, 60)
                .iter()
                .all(|line| !matches!(line.hit, Some(LineHit::RetryTurn { .. }))),
            "取消这类失败不该给重试按钮"
        );
    }

    #[test]
    fn foreground_interrupt_shows_a_continue_button_with_f6_and_hover_highlight() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), "旧任务".to_string(), Vec::new(), Vec::new());
        state.interrupt_turn();

        let display = display_lines(&state, 60);
        let row = display
            .iter()
            .find(|line| matches!(line.hit, Some(LineHit::ContinueTurn { .. })))
            .expect("前台取消后要有可点击的 [ 继续 ] 按钮");
        let text = text_of(&row.line);
        assert!(text.contains("[ 继续 ]"), "{text:?}");
        assert!(text.contains("F6"), "按钮旁要提示 F6 快捷键：{text:?}");
        assert!(
            row.button.is_none(),
            "继续按钮不能占卡片按钮区间，否则会被 on_card_button 抢先吞掉"
        );
        let button_span = row
            .line
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "[ 继续 ]")
            .expect("继续按钮 span");
        assert_eq!(
            button_span.style.fg,
            Some(Color::Blue),
            "未悬停时继续按钮是蓝色"
        );
        let index = match &row.hit {
            Some(LineHit::ContinueTurn { index }) => *index,
            other => panic!("命中应是继续按钮：{other:?}"),
        };
        assert_eq!(
            state.continue_button_state(index),
            ContinueTurnState::Ready
        );

        // 悬停转淡黄；失败「重试」不出现在取消提示上。
        state.set_continue_button_hover(true);
        let hovered = display_lines(&state, 60);
        let row = hovered
            .iter()
            .find(|line| matches!(line.hit, Some(LineHit::ContinueTurn { .. })))
            .expect("按钮还在");
        let button_span = row
            .line
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "[ 继续 ]")
            .expect("继续按钮 span");
        assert_eq!(button_span.style.fg, Some(Color::Yellow));
        assert!(
            hovered
                .iter()
                .all(|line| !matches!(line.hit, Some(LineHit::RetryTurn { .. }))),
            "前台取消不是失败重试，不能同时出现重试按钮"
        );

        // 状态行明确标注前台取消并提示继续键位。
        let status = runtime_status(&state, 80).expect("前台取消后应有状态提示");
        let joined: String = status
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(joined.contains("前台回合已取消"), "{joined:?}");
        assert!(joined.contains("F6"), "{joined:?}");
    }

    #[test]
    fn queued_continue_is_muted_and_not_clickable_and_narrow_windows_drop_it_cleanly() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), "旧任务".to_string(), Vec::new(), Vec::new());
        state.interrupt_turn();
        assert!(state.queue_continue_turn());

        let display = display_lines(&state, 60);
        assert!(
            display
                .iter()
                .all(|line| !matches!(line.hit, Some(LineHit::ContinueTurn { .. }))),
            "已排入待执行的继续按钮不能再点（防连击）"
        );
        let row = display
            .iter()
            .find(|line| text_of(&line.line).contains("[ 继续 ]"))
            .expect("排队状态仍要显示继续按钮的等待状态");
        let text = text_of(&row.line);
        assert!(text.contains("已排入"), "{text:?}");
        let button_span = row
            .line
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "[ 继续 ]")
            .expect("继续按钮 span");
        assert_eq!(button_span.style.fg, Some(Color::DarkGray));

        // 窄窗口：按钮本身需要 1 格缩进 + 8 列，宽度 8 时整行省略；宽度 9 只画按钮、不带 F6。
        let mut narrow = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        narrow.begin_turn("t1".to_string(), "旧任务".to_string(), Vec::new(), Vec::new());
        narrow.interrupt_turn();
        assert!(
            display_lines(&narrow, 8)
                .iter()
                .all(|line| !text_of(&line.line).contains("[ 继续 ]")),
            "太窄放不下按钮时不画半个按钮，F6 仍可用"
        );
        let fits = display_lines(&narrow, 9);
        let row = fits
            .iter()
            .find(|line| matches!(line.hit, Some(LineHit::ContinueTurn { .. })))
            .expect("宽度 9 正好放下按钮");
        assert_eq!(text_of(&row.line), " [ 继续 ]");
        assert!(
            display_lines(&narrow, 11)
                .iter()
                .all(|line| !text_of(&line.line).contains("F6")),
            "放得下按钮但放不下快捷键提示时不能越界"
        );
    }

    fn started_card_state(name: &str, id: &str, arguments: serde_json::Value) -> (AppState, omnicrawl_core::ToolCall) {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), "跑工具".to_string(), Vec::new(), Vec::new());
        let call = omnicrawl_core::ToolCall {
            name: name.to_string(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
            id: id.to_string(),
            function_name: name.to_string(),
        };
        state.apply(
            &omnicrawl_ipc::bridge::HostEvent::ToolStarted(
                omnicrawl_ipc::bridge::ToolStartedPayload {
                    step: 1,
                    call: call.clone(),
                },
            ),
            Instant::now(),
        );
        (state, call)
    }

    #[test]
    fn running_tool_card_shows_stop_button_only_when_executing_and_stoppable() {
        let (mut state, call) = started_card_state("bash", "c1", json!({"command": "sleep 9"}));
        // 只有流式/开工卡、还没进入执行层：不能停止，也不该画按钮，避免误触。
        assert!(
            display_lines(&state, 80)
                .iter()
                .all(|line| line.button.is_none()),
            "未真正执行的卡不该有 [ 停止 ]"
        );

        state.begin_tool_run(&call, Instant::now());
        let display = display_lines(&state, 80);
        let row = display
            .iter()
            .find(|line| line.button.is_some())
            .expect("正在执行且可停止的工具卡要有 [ 停止 ] 按钮");
        assert!(text_of(&row.line).ends_with("[ 停止 ]"), "{:?}", text_of(&row.line));
        assert_eq!(row.button_kind, Some(CardButtonKind::ToolStop));
        let area = Rect::new(0, 0, 80, 20);
        let row_index = display
            .iter()
            .position(|line| line.button.is_some())
            .unwrap();
        let columns = card_button_columns(&state, area, 0, row_index).expect("按钮列区间");
        assert_eq!(columns.1, display_width("[ 停止 ]") as u16);
        assert_eq!(card_button_kind(&state, area, 0, row_index), Some(CardButtonKind::ToolStop));

        // 悬停提亮，但只属于这张卡的按钮。
        state.set_stop_button_hover(Some("c1".to_string()));
        let hovered = display_lines(&state, 80);
        let row = hovered.iter().find(|line| line.button.is_some()).unwrap();
        let span = row.line.spans.last().unwrap();
        assert_eq!(span.content.as_ref(), "[ 停止 ]");
        assert_eq!(span.style.fg, Some(Color::Yellow));

        // 结果回来后按钮与可停止标志一起消失。
        let result = omnicrawl_core::ToolResult {
            ok: true,
            output: "done".to_string(),
            full_output: String::new(),
            error_code: None,
            retryable: false,
        };
        state.finish_tool_run(&call, &result, Instant::now());
        assert!(!state.is_tool_stoppable("c1"));
        assert!(
            display_lines(&state, 80)
                .iter()
                .all(|line| line.button.is_none()),
            "结束后不留停止按钮"
        );
    }

    #[test]
    fn monitor_card_keeps_its_own_stop_button_even_when_the_call_is_stoppable() {
        let (mut state, call) = started_card_state(
            "monitor",
            "call_9",
            json!({"action": "poll", "monitor_id": "monitor-abc", "wait_seconds": 60}),
        );
        state.begin_tool_run(&call, Instant::now());
        assert!(state.is_tool_stoppable("call_9"));
        let display = display_lines(&state, 100);
        let row = display
            .iter()
            .find(|line| line.button.is_some())
            .expect("monitor 卡要有「立即结束」");
        let text = text_of(&row.line);
        assert!(text.ends_with("[立即结束]"), "{text:?}");
        assert!(!text.contains("[ 停止 ]"), "沿用 monitor 卡自己的停止按钮：{text:?}");
        assert_eq!(row.button_kind, Some(CardButtonKind::MonitorStop));
    }

    #[test]
    fn runtime_status_shows_f8_hint_only_with_stoppable_tools_and_keeps_esc_offset() {
        let (mut state, call) = started_card_state("bash", "c1", json!({"command": "sleep 9"}));
        let joined = |state: &AppState, width: usize| {
            let status = runtime_status(state, width).expect("运行中应有状态行");
            let text: String = status
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            let esc = status.esc.expect("运行中应有 ESC 提示");
            // 偏移量必须正好指向 `[ ESC ]` 在整行里的显示列。
            let prefix: String = status
                .spans
                .iter()
                .take_while(|span| span.content.as_ref() != "[ ESC ]")
                .map(|span| span.content.as_ref())
                .collect();
            assert_eq!(esc.0 as usize, display_width(&prefix));
            text
        };
        let without = joined(&state, 80);
        assert!(!without.contains("F8"), "没有可停止工具时不显示 F8：{without:?}");

        state.begin_tool_run(&call, Instant::now());
        let with = joined(&state, 80);
        assert!(with.contains("[ F8 停止工具 ]"), "{with:?}");
        assert!(with.ends_with("[ ESC ]"), "{with:?}");

        // 窄窗口优先保住状态与 ESC，放弃 F8 提示。
        let narrow = joined(&state, 24);
        assert!(!narrow.contains("F8"), "{narrow:?}");
        assert!(narrow.ends_with("[ ESC ]"), "{narrow:?}");
    }

    #[test]
    fn retry_marks_the_old_failure_spent_and_reuses_the_user_message() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn(
            "t1".to_string(),
            "重发我".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.fail_turn_with("网络中断".to_string(), true);
        let index = state.last_failure_slot().expect("有失败记录");

        let text = state.retry_failure(index).expect("可重试");
        assert_eq!(text, "重发我", "重试要复用原来那条用户消息");
        // 点过一次后按钮消失：避免连点重复重发。
        assert!(!state.failure_is_retryable(index));
        assert!(state.retry_failure(index).is_none());

        let display = display_lines(&state, 60);
        assert!(
            display
                .iter()
                .all(|line| !matches!(line.hit, Some(LineHit::RetryTurn { .. }))),
            "用过的失败记录不该再画按钮"
        );
    }

    #[test]
    fn retry_without_a_user_message_is_refused() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        // 没有前置用户消息的失败（例如会话恢复后的中断提示）不该重发任何东西。
        state.fail_turn_with("上一回合在会话恢复前中断。".to_string(), true);
        let index = state.last_failure_slot().expect("有失败记录");
        assert!(state.retry_failure(index).is_none());
    }

    #[test]
    fn retry_resends_the_document_paths_note_for_the_model() {
        // 界面记录只存用户正文（路径另挂在 documents 上）；重试发给模型的文本要把
        // 「粘贴的文档：」注脚按 documents 补回来，模型才能继续按路径读文件。
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn(
            "t1".to_string(),
            "读一下 plan.md ".to_string(),
            Vec::new(),
            vec!["C:/a/plan.md".to_string()],
        );
        state.fail_turn_with("网络中断".to_string(), true);
        let index = state.last_failure_slot().expect("有失败记录");
        assert_eq!(
            state.retry_failure(index).expect("可重试"),
            "读一下 plan.md \n\n粘贴的文档：\nC:/a/plan.md"
        );
    }

    #[test]
    fn empty_conversation_shows_welcome_logo_only() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        let rendered = plain(&display_lines(&state, 40));
        assert_eq!(
            rendered.len(),
            LOGO_OFFSET_ROWS + 8,
            "空会话首屏是下移四行的 8 行块字：{rendered:?}"
        );
        assert!(
            rendered[..LOGO_OFFSET_ROWS].iter().all(String::is_empty),
            "Logo 上方是空白行（对映 offset: 0 4）：{rendered:?}"
        );
        // 水平居中：块字行首有居中留白（对映 `content-align: center`）。
        assert!(
            rendered[LOGO_OFFSET_ROWS + 2]
                .trim_start()
                .starts_with("██████"),
            "{:?}",
            rendered[LOGO_OFFSET_ROWS + 2]
        );
        assert!(
            rendered[LOGO_OFFSET_ROWS + 2].starts_with(' '),
            "Logo 应居中而非贴左边：{:?}",
            rendered[LOGO_OFFSET_ROWS + 2]
        );

        // 系统提示（`/new` 的回执就是这一种）不算对话内容：Logo 留在原处，提示排在它后面。
        state.notice("已新开会话。".to_string());
        let with_notice = plain(&display_lines(&state, 40));
        assert!(
            with_notice[LOGO_OFFSET_ROWS + 2]
                .trim_start()
                .starts_with("██████"),
            "一条提示不该把欢迎 Logo 顶掉（`/new` 之后只剩空白即此）：{with_notice:?}"
        );
        assert!(
            with_notice
                .iter()
                .skip(LOGO_OFFSET_ROWS + 8)
                .any(|line| line.trim_start().starts_with("· 已新开会话")),
            "提示行要接在 Logo 之后，不能连回执一起丢掉：{with_notice:?}"
        );

        // 对话内容出现后欢迎块仍留在显示流最上方（随对话一起滚动，可上滑回看），
        // 但它不写进 records（不属于会话历史）；清空会话后自然回到只有欢迎块的首屏。
        let before_records = state.records.len();
        state
            .records
            .push(Record::User(crate::state::UserRecord::text_only("你好")));
        let with_record = plain(&display_lines(&state, 40));
        assert!(
            with_record[LOGO_OFFSET_ROWS + 2]
                .trim_start()
                .starts_with("██████"),
            "发消息后 Logo 应留在会话最上方：{with_record:?}"
        );
        assert_eq!(
            state.records.len(),
            before_records + 1,
            "欢迎块只是显示，不算会话记录"
        );
        assert!(
            with_record
                .iter()
                .skip(LOGO_OFFSET_ROWS + 8)
                .any(|line| line.contains("你好")),
            "用户消息应出现在 Logo 与模型信息下方：{with_record:?}"
        );
        state.records.clear();
        assert_eq!(
            plain(&display_lines(&state, 40)).len(),
            LOGO_OFFSET_ROWS + 8
        );
    }

    /// 只有「尾部在长」才算新行：流式正文、新记录是尾部；展开上面某张卡不是。
    ///
    /// 读者滚上去看历史时，`AppState::hold_reading_position` 靠这个数把偏移一起推高；
    /// 要是把上方的变动也算进来，读者手里的画面会被莫名往前推。
    #[test]
    fn tail_growth_counts_only_the_messages_tail() {
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        state
            .records
            .push(Record::User(crate::state::UserRecord::text_only("第一问")));
        state.records.push(Record::Reasoning(
            (0..12)
                .map(|index| format!("思考第 {index} 行"))
                .collect::<Vec<_>>()
                .join("\n"),
        ));
        state
            .records
            .push(Record::Assistant("第一答的一行".to_string()));
        let _ = display_lines(&state, 60);
        assert_eq!(state.take_tail_growth(), 0, "首次建缓存不是尾部增长");

        // 尾部追加一条记录（与流式落尾同一条路径）：算尾部增长。
        state.notice("新到的提示".to_string());
        let _ = display_lines(&state, 60);
        let growth = state.take_tail_growth();
        assert!(growth > 0, "尾部追加应当记账，实际 {growth}");

        // 上方那条思考段展开（折叠几行 → 全文十二行）：脏点在前面的块，不算尾部。
        state.toggle_reasoning_expanded(1);
        let _ = display_lines(&state, 60);
        assert_eq!(
            state.take_tail_growth(),
            0,
            "上方记录变长不是尾部增长（否则读者手里的画面会被往前推）"
        );
    }

    #[test]
    fn hovering_a_badge_segment_paints_only_that_segment_amber() {
        let mut state = AppState::new(
            "demo".to_string(),
            "deepseek-4.1-flash".to_string(),
            ApprovalMode::Review,
        );
        state.logo.set_subtitle(welcome_logo::session_badge_text(
            "deepseek-4.1-flash",
            "high",
            "review",
            1,
        ));
        state.set_welcome_badge_hover(Some(0)); // 模型名
        let lines = display_lines(&state, 120);
        let badge = lines.last().expect("徽标是最后一行").line.clone();
        let model = badge
            .spans
            .iter()
            .find(|span| span.content.starts_with("deepseek"))
            .expect("徽标里有模型名");
        assert_eq!(
            model.style.fg,
            Some(Color::Yellow),
            "悬停段染成淡黄色：{:?}",
            badge.spans
        );
        let separator = badge
            .spans
            .iter()
            .find(|span| span.content.contains('*'))
            .expect("徽标里有分隔符");
        assert_ne!(
            separator.style.fg,
            Some(Color::Yellow),
            "分隔符与其余段不变色：{:?}",
            badge.spans
        );
    }

    #[test]
    fn records_render_prefixes_and_wrap_to_width() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn(
            "t1".to_string(),
            "这是一个很长的用户问题需要折行".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.apply(
            &omnicrawl_ipc::bridge::HostEvent::Delta(omnicrawl_ipc::bridge::TextPayload {
                text: "回答".to_string(),
            }),
            Instant::now(),
        );
        let all = plain(&display_lines(&state, 20));
        let rendered = &all[welcome_block_len(&state)..];
        assert!(rendered[1].starts_with(" ◆ 这是一个很长"), "{rendered:?}");
        assert!(rendered[2].starts_with(" ╰ "), "{rendered:?}");
        assert!(
            rendered
                .iter()
                .any(|line| line.trim_start().starts_with("◇ 回答")),
            "{rendered:?}"
        );
        for line in rendered {
            assert!(display_width(line) <= 20, "行超宽：{line:?}");
        }
    }

    /// 用户正文折行后每行都必须落在文本区内，且一个字都不能少。
    #[test]
    fn user_text_wraps_without_dropping_characters() {
        let text = "修改提问建议功能：把纯BM25改成先让主模型识别操作关键词与技能关键词再分组检索。"
            .repeat(3);
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn("t1".to_string(), text.clone(), Vec::new(), Vec::new());
        for width in [2, 4, 5, 12, 41, 80, 120] {
            let rows = record_lines(&state, 0, width);
            let mut body = String::new();
            for row in &rows[1..] {
                assert!(row.line.width() <= usize::from(width), "{:?}", row.line);
                let from = usize::from(row.content_start);
                body.push_str(&slice_columns(&row.line, from, usize::MAX));
            }
            assert_eq!(body, text, "折行不得吞字，宽度 {width}");
        }
    }

    #[test]
    fn user_selection_skips_the_rail_but_preserves_indentation() {
        let mut state = AppState::new("demo".into(), "m".into(), ApprovalMode::Manual);
        let body = "第一行\n\n    ◆ 代码";
        state.begin_turn("t1".into(), body.into(), Vec::new(), Vec::new());
        let rows = display_lines(&state, 40);
        let start = rows
            .iter()
            .position(|row| text_of(&row.line).contains("第一行"))
            .unwrap();
        state.begin_selection(start, 0);
        state.extend_selection(start + 2, 40);
        assert_eq!(selection_text(&state, 40).as_deref(), Some(body));
    }

    #[test]
    fn skill_names_wrap_as_units_under_the_request() {
        let mut state = AppState::new("demo".into(), "m".into(), ApprovalMode::Manual);
        let text = "调整会话页\n\n建议使用skills：ui-design、prototype、codebase-design。";
        state.begin_turn("t1".into(), text.into(), Vec::new(), Vec::new());
        let wide = record_lines(&state, 0, 80);
        assert_eq!(
            plain(&wide),
            [
                "",
                " ◆ 调整会话页",
                " ╰ 建议 Skill  ui-design · prototype · codebase-design",
            ]
        );
        assert_eq!(wide[1].line.spans[0].style.fg, Some(Color::Cyan));
        assert_eq!(wide[1].line.spans[1].style.bg, None);
        assert_eq!(wide[2].line.spans[2].style.fg, Some(Color::Cyan));
        let narrow = plain(&record_lines(&state, 0, 36));
        assert_eq!(narrow[2], " │ 建议 Skill  ui-design · prototype");
        assert_eq!(narrow[3], " ╰             codebase-design");
        for width in 5..80 {
            let rows = record_lines(&state, 0, width);
            assert!(rows.iter().all(|row| row.line.width() <= width as usize));
            let content: String = rows
                .iter()
                .skip(1)
                .map(|row| slice_columns(&row.line, row.content_start.into(), usize::MAX))
                .collect();
            let names = content.replace([' ', '·'], "").replace("Skill", "");
            assert_eq!(names, "调整会话页建议ui-designprototypecodebase-design");
        }
    }

    #[test]
    fn subagent_window_record_renders_one_notice_line() {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        // 不拉真窗口：用例只验消息流里那一行提示。
        state.subagent_stream_root =
            std::env::temp_dir().join(format!("oc-conv-subwin-{}", std::process::id()));
        state.apply(
            &omnicrawl_ipc::bridge::HostEvent::SubagentEvent(
                omnicrawl_ipc::bridge::SubagentEventPayload {
                    name: "subagent.task.running".to_string(),
                    payload: serde_json::json!({
                        "task_id": "t1",
                        "batch_id": "batch-1",
                        "agent_type": "reviewer",
                        "description": "审查改动",
                    }),
                },
            ),
            Instant::now(),
        );
        // 宽度留够：提示行带着完整流水路径，折行会切断文件名。
        let rendered = plain(&display_lines(&state, 200));
        let line = rendered
            .iter()
            .find(|line| line.contains("子代理在独立窗口运行"))
            .unwrap_or_else(|| panic!("应有窗口受理提示：{rendered:?}"));
        assert!(line.contains("batch-1"), "{line}");
        assert!(line.contains("batch-1.jsonl"), "{line}");
        // 主会话不再画进度树，也不接受点击命中。
        assert!(!rendered.iter().any(|line| line.contains("子任务进度")));
        assert!(display_lines(&state, 200)
            .iter()
            .all(|line| line.hit.is_none()));
        let _ = std::fs::remove_dir_all(&state.subagent_stream_root);
    }

    /// 显现截断只影响渲染：`visible` 之内的文字会画出来，未显现的部分不会提前出现。
    #[test]
    fn reasoning_reveal_truncates_rendered_text_only() {
        let text = "一二三四五六七八九十";
        let mut partial = Vec::new();
        push_reasoning(&mut partial, text, 20, 0, false, 3);
        let rendered = plain(&partial);
        assert!(rendered[0].contains("一二三"), "{rendered:?}");
        assert!(
            !rendered[0].contains("四"),
            "未显现的部分不该画出来：{rendered:?}"
        );

        // 一个字都没显现时正文整行都不出现（仍保留那行位置，避免首字到达时凭空多一行）。
        let mut zero = Vec::new();
        push_reasoning(&mut zero, text, 20, 0, false, 0);
        let empty = plain(&zero);
        assert_eq!(empty.len(), 2, "空正文行 + 提示行：{empty:?}");
        assert!(empty[0].trim().is_empty(), "正文还是空的：{empty:?}");
        assert!(empty[1].contains("⋯ 思考"), "{empty:?}");

        // 截断只是前缀裁剪：显现到最后时，全量结果包含整段文字且以同一前缀开头。
        let mut full = Vec::new();
        push_reasoning(&mut full, text, 20, 0, false, text.chars().count());
        let full_text: String = plain(&full)
            .iter()
            .map(|line| line.trim().to_string())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            full_text.contains(text),
            "全量渲染应当包含整段文字：{full_text:?}"
        );
        assert!(
            plain(&full)[0].contains("一二三"),
            "全量结果以同一前缀开头：{:?}",
            plain(&full)
        );
    }

    #[test]
    fn reasoning_without_readable_text_draws_no_block() {
        // 空串、空白、以及 `"""` / `…` / `...` 这类占位标点：都不是可读的思考内容。
        for text in ["", "   ", "\n", "\"\"\"", "…", "...", "——"] {
            let mut lines = Vec::new();
            push_reasoning(&mut lines, text, 40, 0, false, text.chars().count());
            assert!(
                lines.is_empty(),
                "没有正文时连空暗带和提示行都不该出现：{text:?} → {:?}",
                plain(&lines)
            );
        }

        // 整条记录也整块不占位：连它上面那行分隔空行都省掉，屏幕上不留空洞。
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.records.push(Record::Reasoning("\"\"\"".to_string()));
        let all = plain(&display_lines(&state, 40));
        let rendered = &all[welcome_block_len(&state)..];
        assert!(
            rendered.iter().all(|line| line.trim().is_empty()),
            "空思考段只剩记录流末尾那条留白，不该有内容行：{rendered:?}"
        );

        // 真内容照常画：正文 + 提示行（分隔空行与末尾留白不算）。
        state.records[0] = Record::Reasoning("想一下".to_string());
        state.touch_conversation();
        let all = plain(&display_lines(&state, 40));
        let rendered = &all[welcome_block_len(&state)..];
        let painted: Vec<&String> = rendered
            .iter()
            .filter(|line| !line.trim().is_empty())
            .collect();
        assert_eq!(painted.len(), 2, "正文 + 提示：{rendered:?}");
        assert!(painted[0].contains("想一下"), "{rendered:?}");
        assert!(painted[1].contains("⋯ 思考"), "{rendered:?}");
    }

    #[test]
    fn reasoning_collapses_to_latest_lines_with_hint() {
        // 用空行分段：Markdown 会把同一段里的换行当软换行合并成一行（与 Python `uniform_gray` 同义）。
        let text: String = (1..=8).map(|index| format!("想法{index}\n\n")).collect();
        let mut lines = Vec::new();
        push_reasoning(&mut lines, text.trim_end(), 20, 3, false, usize::MAX);
        let rendered = plain(&lines);
        assert_eq!(rendered.len(), REASONING_TAIL + 1, "五行正文 + 一行提示");
        assert!(
            rendered[0].contains("想法4"),
            "应显示最新五行：{rendered:?}"
        );
        assert!(
            rendered[rendered.len() - 1].contains("思考已折叠"),
            "{rendered:?}"
        );
        assert_eq!(
            lines[0].hit,
            Some(LineHit::Reasoning { index: 3 }),
            "思考段可点击，命中带上记录下标"
        );

        // 展开态显示全部行，提示语随之变化。
        let mut expanded = Vec::new();
        push_reasoning(&mut expanded, text.trim_end(), 20, 3, true, usize::MAX);
        let rendered = plain(&expanded);
        assert_eq!(rendered.len(), 9, "八行正文 + 一行提示");
        assert!(rendered[0].contains("想法1"), "{rendered:?}");
        assert!(rendered[8].contains("已展开，共 8 行"), "{rendered:?}");
    }

    #[test]
    fn tool_card_is_borderless_with_status_dot_and_sampled_body() {
        let state = state_with_tool(true, 9);
        let display = display_lines(&state, 40);
        let rendered = plain(&display);
        let title = rendered
            .iter()
            .find(|line| line.contains("bash"))
            .expect("应有工具卡标题");
        assert!(title.starts_with(" ● "), "标题行首是状态色点：{title:?}");
        assert!(
            title.contains(" · ✓ 成功 · "),
            "标题带状态与耗时尾段：{title:?}"
        );
        assert!(title.contains("1.5s"), "{title:?}");
        assert!(
            !rendered
                .iter()
                .any(|line| line.contains('┌') || line.contains('│') || line.contains('└')),
            "方案 6：工具卡不再画边框：{rendered:?}"
        );
        // 正文行 = 消息内边距 + BODY_INDENT 缩进；缩略态是首 2 行 + 提示行 + 尾 2 行。
        let body: Vec<&String> = rendered
            .iter()
            .filter(|line| line.trim_start().starts_with("行"))
            .collect();
        assert_eq!(
            body.len(),
            TOOL_HEAD_LINES + TOOL_TAIL_LINES,
            "缩略态只留首尾各两行：{body:?}"
        );
        assert!(
            body.iter()
                .all(|line| line.starts_with(&format!("{MESSAGE_PAD}{TOOL_BODY_INDENT}"))),
            "正文应缩进到消息内边距 + BODY_INDENT：{body:?}"
        );
        let hint_line = rendered
            .iter()
            .find(|line| line.contains("点击展开 5 行"))
            .expect("应有省略提示行");

        // 提示行带 ToolHint 命中，其余卡片行是 ToolCard。
        let hint = display
            .iter()
            .find(|line| matches!(line.hit, Some(LineHit::ToolHint { .. })))
            .expect("应有提示行命中");
        assert_eq!(text_of(&hint.line), *hint_line);
    }

    #[test]
    fn expanding_a_tool_card_shows_full_body_and_drops_the_hint() {
        let mut state = state_with_tool(true, 9);
        state.expand_tool("c1");
        let rendered = plain(&display_lines(&state, 40));
        let body: Vec<&String> = rendered
            .iter()
            .filter(|line| line.trim_start().starts_with("行"))
            .collect();
        assert_eq!(body.len(), 9, "展开态显示完整正文：{body:?}");
        assert!(
            !rendered.iter().any(|line| line.contains("点击展开")),
            "{rendered:?}"
        );

        // 收起后回到缩略态（首尾各两行 + 提示行）。
        assert!(state.collapse_tool("c1"));
        assert_eq!(
            plain(&display_lines(&state, 40))
                .iter()
                .filter(|line| line.trim_start().starts_with("行"))
                .count(),
            TOOL_HEAD_LINES + TOOL_TAIL_LINES
        );
    }

    /// 把若干行拼成一份富文本正文（对映 `tool_disclosure_body` 的返回类型）。
    fn styled_lines<I, S>(lines: I) -> StyledText
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let joined: Vec<String> = lines.into_iter().map(Into::into).collect();
        StyledText::styled(&joined.join("\n"), "")
    }

    fn plain_text(lines: &[StyledText]) -> Vec<String> {
        lines.iter().map(|line| line.plain()).collect()
    }

    /// 起一个指定工具名的卡片（`state_with_tool` 的泛化版）。
    /// 1x1 红点 PNG（与 `image_preview` 单测用的是同一样本）。
    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

    /// 直接往预览存储里注册一张附件（跳过宿主批次，这里只测渲染）。
    fn register_test_image(state: &mut AppState, call_id: &str, base64: &str) {
        let attachment = omnicrawl_controllers::types::ToolImageAttachment {
            media_type: "image/png".to_string(),
            data_base64: base64.to_string(),
            filename: "a.png".to_string(),
            detail: "auto".to_string(),
        };
        state
            .image_previews()
            .borrow_mut()
            .register(call_id, &[attachment]);
        state.touch_conversation();
    }

    /// 等后台解码完成并取回缩略图；返回块的行数。
    fn settle_test_image(state: &mut AppState) -> u16 {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while Instant::now() < deadline {
            if state.tick_image_previews() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // 取行会顺带把缩略图补到当前宽度。
        let _ = display_lines(state, 80);
        state
            .image_previews()
            .borrow()
            .block_size("c1", 79)
            .expect("缩略图应当已经建好")
            .1
    }

    fn state_with_named_tool(name: &str, arguments: serde_json::Value, output: &str) -> AppState {
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.telemetry.context_window = Some(1_000_000);
        state.begin_turn(
            "t1".to_string(),
            "跑工具".to_string(),
            Vec::new(),
            Vec::new(),
        );
        let now = Instant::now();
        let call = omnicrawl_core::ToolCall {
            name: name.to_string(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
            id: "c1".to_string(),
            function_name: name.to_string(),
        };
        state.apply(
            &omnicrawl_ipc::bridge::HostEvent::ToolStarted(
                omnicrawl_ipc::bridge::ToolStartedPayload {
                    step: 1,
                    call: call.clone(),
                },
            ),
            now,
        );
        state.apply(
            &omnicrawl_ipc::bridge::HostEvent::ToolFinished(
                omnicrawl_ipc::bridge::ToolEventPayload {
                    call,
                    result: omnicrawl_core::ToolResult {
                        ok: true,
                        output: output.to_string(),
                        full_output: String::new(),
                        error_code: None,
                        retryable: false,
                    },
                },
            ),
            now + std::time::Duration::from_millis(1500),
        );
        state
    }

    /// 子代理调用卡的「查看会话」入口：跟在工具调用后面单独一行，灰色、悬停转淡黄。
    #[test]
    fn a_subagent_card_gets_a_grey_view_session_button_after_the_call() {
        let mut state = state_with_named_tool("subagent_run", serde_json::json!({}), "完成");
        state.subagent_stream_root =
            std::env::temp_dir().join(format!("oc-conv-view-{}", std::process::id()));
        state.apply(
            &omnicrawl_ipc::bridge::HostEvent::SubagentEvent(
                omnicrawl_ipc::bridge::SubagentEventPayload {
                    name: "subagent.batch.created".to_string(),
                    payload: serde_json::json!({
                        "batch_id": "batch-1",
                        "origin_call_id": "c1",
                    }),
                },
            ),
            Instant::now(),
        );

        let display = display_lines(&state, 60);
        let row = display
            .iter()
            .find(|line| line.button.is_some())
            .expect("子代理调用卡要有「查看会话」按钮");
        assert_eq!(text_of(&row.line).trim(), "[查看会话]");
        assert_eq!(
            row.line.spans.last().map(|span| span.style.fg),
            Some(Some(Color::DarkGray)),
            "未悬停时按钮是灰色"
        );

        // 悬停：同一张卡的按钮转淡黄。
        state.set_subagent_view_hover(Some("c1".to_string()));
        let row = display_lines(&state, 60)
            .into_iter()
            .find(|line| line.button.is_some())
            .expect("按钮还在");
        assert_eq!(
            row.line.spans.last().map(|span| span.style.fg),
            Some(Some(Color::Yellow)),
            "悬停时按钮要变黄"
        );
        let _ = std::fs::remove_dir_all(&state.subagent_stream_root);
    }

    /// 批次收尾后入口撤下：窗口进程会自己关，按钮留着只能点出一个马上退出的空窗。
    #[test]
    fn a_finished_subagent_batch_removes_the_button() {
        let mut state = state_with_named_tool("subagent_run", serde_json::json!({}), "完成");
        state.subagent_stream_root =
            std::env::temp_dir().join(format!("oc-conv-view-done-{}", std::process::id()));
        for name in ["subagent.batch.created", "subagent.batch.finished"] {
            state.apply(
                &omnicrawl_ipc::bridge::HostEvent::SubagentEvent(
                    omnicrawl_ipc::bridge::SubagentEventPayload {
                        name: name.to_string(),
                        payload: serde_json::json!({
                            "batch_id": "batch-2",
                            "origin_call_id": "c1",
                        }),
                    },
                ),
                Instant::now(),
            );
        }
        assert!(
            display_lines(&state, 60)
                .iter()
                .all(|line| line.button.is_none()),
            "收尾后不该再有「查看会话」"
        );
        let _ = std::fs::remove_dir_all(&state.subagent_stream_root);
    }

    #[test]
    fn collapsed_body_keeps_head_and_tail() {
        let body = styled_lines((1..=9).map(|index| format!("行{index}")));
        let (head, hidden, tail) = collapsed_body("bash", &body);
        assert_eq!(plain_text(&head), vec!["行1", "行2"]);
        assert_eq!(hidden, 5);
        assert_eq!(plain_text(&tail), vec!["行8", "行9"]);

        // 有效行不超过上限时原样返回（含空行的正文按非空行计数）。
        let short = styled_lines(["行1", "", "行2"]);
        let (head, hidden, tail) = collapsed_body("bash", &short);
        assert_eq!(head.len(), 3);
        assert_eq!(hidden, 0);
        assert!(tail.is_empty());
    }

    #[test]
    fn write_file_body_is_not_folded() {
        // 文件变更工具豁免五行限制（对映 `UNLIMITED_TOOL_NAMES`）。
        let body = styled_lines((1..=9).map(|index| format!("行{index}")));
        let (head, hidden, tail) = collapsed_body("write_file", &body);
        assert_eq!(head.len(), 9);
        assert_eq!(hidden, 0);
        assert!(tail.is_empty());
    }

    #[test]
    fn read_body_is_hidden_and_file_change_body_is_not() {
        // read 的正文由对映层直接隐藏（正文为空，不保留提示行）。
        let read =
            state_with_named_tool("read", json!({"path": "a.py"}), "文件正文不应出现在对话里");
        let rendered = plain(&display_lines(&read, 80));
        assert!(
            !rendered.iter().any(|line| line.contains("文件正文")),
            "read 的正文应被隐藏：{rendered:?}"
        );
        assert!(
            !rendered.iter().any(|line| line.contains("点击展开")),
            "正文为空时不应出现提示行：{rendered:?}"
        );

        // write_file 的正文来自参数（diff 预览），而不是工具输出。
        let write = state_with_named_tool(
            "write_file",
            json!({"path": "a.py", "content": "行1\n行2\n行3\n行4\n行5\n行6\n行7"}),
            "已写入 a.py",
        );
        let rendered = plain(&display_lines(&write, 80));
        assert!(
            rendered.iter().any(|line| line.contains("行1")),
            "write_file 应显示 diff 正文：{rendered:?}"
        );
        assert!(
            !rendered.iter().any(|line| line.contains("点击展开")),
            "文件变更工具豁免折叠：{rendered:?}"
        );
    }

    #[test]
    fn image_tools_show_a_placeholder_block_instead_of_their_payload() {
        // `read_image` 的文本载荷是紧凑 JSON，对用户没有意义：正文位置给图片。
        let mut state = state_with_named_tool(
            "read_image",
            json!({"path": "shot.png", "prompt": "描述"}),
            "{\"path\":\"shot.png\",\"media_type\":\"image/png\",\"bytes\":12}",
        );
        // 附件还没注册时按普通载荷走（正文照旧，不会先空一块再补图）。
        let rendered = plain(&display_lines(&state, 80));
        assert!(
            rendered.iter().any(|line| line.contains("media_type")),
            "没有附件时仍应显示载荷：{rendered:?}"
        );

        register_test_image(&mut state, "c1", PNG_1X1);
        // 解码还没落定：先铺一行「正在准备」，不留空白洞。
        let rendered = plain(&display_lines(&state, 80));
        assert!(
            rendered.iter().any(|line| line.contains("正在准备图片")),
            "解码期间应有提示行：{rendered:?}"
        );
        assert!(
            !rendered.iter().any(|line| line.contains("media_type")),
            "载荷应当已经让位：{rendered:?}"
        );

        // 解码完成后换成整块占位行，行数 = 缩略图的行数。
        let rows = settle_test_image(&mut state);
        let lines = display_lines(&state, 80);
        let block: Vec<&DisplayLine> = lines.iter().filter(|line| line.image.is_some()).collect();
        assert_eq!(block.len(), usize::from(rows), "占位行数应与缩略图一致");
        for (offset, line) in block.iter().enumerate() {
            let image = line.image.as_ref().expect("占位行");
            assert_eq!(image.call_id, "c1");
            assert_eq!(image.offset, offset as u16, "块内偏移按行递增");
            assert_eq!(text_of(&line.line).trim(), "", "占位行本身是空白格");
            assert_eq!(
                line.hit,
                Some(LineHit::OpenImage {
                    key: "c1".to_string()
                }),
                "点图片 = 用系统默认应用打开原图"
            );
        }
    }

    #[test]
    fn a_user_message_lists_its_documents_under_the_text() {
        // 文档路径逐行铺在正文下面（与用户要求的 `…\pebrel-paste-xxxx.png` 同形），
        // 多个文档上下叠加、顺序与粘贴一致。
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn(
            "t1".to_string(),
            "总结一下".to_string(),
            Vec::new(),
            vec!["C:/a/报告.pdf".to_string(), "C:/a/名单.docx".to_string()],
        );
        let rendered = plain(&display_lines(&state, 80));
        let text_at = rendered
            .iter()
            .position(|line| line.contains("总结一下"))
            .unwrap_or_else(|| panic!("应有正文行：{rendered:?}"));
        let first_doc = rendered
            .iter()
            .position(|line| line.contains("C:/a/报告.pdf"))
            .unwrap_or_else(|| panic!("应有第一个文档路径：{rendered:?}"));
        let second_doc = rendered
            .iter()
            .position(|line| line.contains("C:/a/名单.docx"))
            .unwrap_or_else(|| panic!("应有第二个文档路径：{rendered:?}"));
        assert!(first_doc > text_at, "文档行在正文下方：{rendered:?}");
        assert!(second_doc > first_doc, "多个文档上下叠加：{rendered:?}");
    }

    #[test]
    fn archived_attachments_keep_suggestions_separate_on_replay() {
        let state = AppState::new("demo".into(), "m".into(), ApprovalMode::Manual);
        let text =
            "看图\n\n建议使用skills：ui-design。\n\n粘贴的图片已保存：\n[ #1 Image ] → a.png";
        let path = std::env::temp_dir()
            .join("a.pdf")
            .to_string_lossy()
            .into_owned();
        let mut live = UserRecord::text_only(text);
        live.documents.push(path.clone());
        let replay = UserRecord::text_only(crate::document_note::append_document_paths(
            text.into(),
            vec![path],
        ));
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        push_user(&mut expected, &live, 48, &state);
        push_user(&mut actual, &replay, 48, &state);
        assert_eq!(actual, expected);
        let rows = plain(&actual);
        assert_eq!(rows[rows.len() - 2], " │ [ #1 Image ] → a.png");
        assert_eq!(rows.last().unwrap(), " ╰ 建议 Skill  ui-design");
    }

    #[test]
    fn a_user_message_with_images_renders_a_thumbnail_block() {
        // 用户粘贴的图片和工具附件走同一条图片通路：正文之后铺一块缩略图占位区。
        let mut state = AppState::new("demo".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn(
            "t1".to_string(),
            "看一下 [ #1 Image ]\n\n建议使用skills：ui-design。".to_string(),
            vec![omnicrawl_ipc::bridge::TurnImageAttachment {
                media_type: "image/png".to_string(),
                data_base64: PNG_1X1.to_string(),
                detail: "auto".to_string(),
            }],
            vec!["C:/a/报告.pdf".into()],
        );
        let rendered = plain(&display_lines(&state, 80));
        let expected = [
            " ◆ 看一下 [ #1 Image ]",
            " │ C:/a/报告.pdf",
            " │ 正在准备图片…",
            " ╰ 建议 Skill  ui-design",
        ];
        assert!(
            rendered.windows(4).any(|rows| rows == expected),
            "{rendered:?}"
        );

        // 解码完成后换成整块占位行，且点击命中是「打开原图」（用户消息不可折叠）。
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while Instant::now() < deadline && !state.tick_image_previews() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let lines = display_lines(&state, 80);
        let block: Vec<&DisplayLine> = lines.iter().filter(|line| line.image.is_some()).collect();
        assert!(!block.is_empty(), "用户消息的图片要占出块");
        let key = block[0].image.as_ref().expect("占位行").call_id.clone();
        for line in block {
            assert_eq!(
                line.hit,
                Some(LineHit::OpenImage { key: key.clone() }),
                "用户消息的图片同样点开原图"
            );
            assert_eq!(text_of(&line.line), " │ ");
        }
        let backend = ratatui::backend::TestBackend::new(83, 6);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, frame.area(), &state))
            .unwrap();
        let screen = terminal.backend().buffer();
        assert_eq!(screen[(2, 1)].symbol(), "◆");
        assert_eq!(screen[(4, 1)].symbol(), "看");
        assert_eq!(screen[(2, 3)].symbol(), "│");
        assert_ne!(screen[(4, 3)].symbol(), " ");
        assert_eq!(screen[(2, 4)].symbol(), "╰");
        for width in [80, 20, 4, 80] {
            let lines = display_lines(&state, width);
            let blocks = image_blocks(&lines);
            let left = if width == 4 { 0 } else { 3 };
            assert_eq!(blocks[0].left, left);
            let previews = state.image_previews().borrow();
            assert_eq!(previews.block_size(&key, width - left), Some((1, 1)));
        }
    }

    #[test]
    fn other_tools_keep_their_plain_body_next_to_an_image() {
        // 同一张卡里的附件不影响别的工具的正文渲染：bash 的输出照旧。
        let mut state = state_with_named_tool("bash", json!({"command": "ls"}), "a.py");
        register_test_image(&mut state, "c1", PNG_1X1);
        settle_test_image(&mut state);
        let rendered = plain(&display_lines(&state, 80));
        assert!(
            rendered.iter().any(|line| line.contains("a.py")),
            "bash 的正文不应被图片顶掉：{rendered:?}"
        );
        assert!(
            !rendered.iter().any(|line| line.contains("正在准备图片")),
            "普通工具的卡片里不该出现图片区：{rendered:?}"
        );
    }

    #[test]
    fn a_window_that_starts_inside_the_image_block_still_finds_the_block_top() {
        // 滚到块中间：窗口里看不到首行，块顶必须由「所见行号 − 块内偏移」反推出来。
        let lines: Vec<DisplayLine> = (0..4)
            .map(|offset| DisplayLine::image_placeholder("c1", offset))
            .collect();
        let blocks = image_blocks(&lines);
        assert_eq!(blocks.len(), 1, "同一块的多行要合成一块");
        assert_eq!(blocks[0].call_id, "c1");
        assert_eq!(blocks[0].top, 0);

        // 只露出最后两行：推算出来的块顶是 -2（第二行在块内偏移 2）。
        let window = &lines[2..];
        let blocks = image_blocks(window);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].top, -2, "块顶落在窗口之上");
    }

    #[test]
    fn two_image_blocks_in_one_window_stay_separate() {
        let mut lines: Vec<DisplayLine> = (0..2)
            .map(|offset| DisplayLine::image_placeholder("a", offset))
            .collect();
        lines.push(DisplayLine::plain(Line::raw("")));
        lines.extend((0..3).map(|offset| DisplayLine::image_placeholder("b", offset)));
        let blocks = image_blocks(&lines);
        assert_eq!(blocks.len(), 2);
        assert_eq!((blocks[0].call_id.as_str(), blocks[0].top), ("a", 0));
        assert_eq!((blocks[1].call_id.as_str(), blocks[1].top), ("b", 3));
    }

    #[test]
    fn a_failed_decode_falls_back_to_the_payload_body() {
        // 附件解不出来（截断的文件、外部工具塞进来的怪数据）时必须回落到原来的载荷正文，
        // 不能把卡片永久停在「正在准备图片」上。
        let mut state = state_with_named_tool(
            "read_image",
            json!({"path": "shot.png", "prompt": "描述"}),
            "{\"path\":\"shot.png\"}",
        );
        register_test_image(&mut state, "c1", "bm90IGFuIGltYWdl");
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while state.has_pending_image_previews() && Instant::now() < deadline {
            state.tick_image_previews();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let rendered = plain(&display_lines(&state, 80));
        assert!(
            !rendered.iter().any(|line| line.contains("正在准备图片")),
            "解码失败后不该停在提示行：{rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.contains("shot.png")),
            "应当回落到载荷正文：{rendered:?}"
        );
    }

    #[test]
    fn long_body_lines_wrap_instead_of_truncating() {
        let long = "甲".repeat(60);
        let state = state_with_named_tool("bash", json!({"command": "echo"}), &long);
        let rendered = plain(&display_lines(&state, 40));
        let body: Vec<&String> = rendered.iter().filter(|line| line.contains('甲')).collect();
        assert!(body.len() > 1, "超宽正文应折行：{body:?}");
        let joined: String = body.iter().map(|line| line.trim().to_string()).collect();
        assert_eq!(joined, long, "折行不应丢字：{body:?}");
        assert!(
            !body.iter().any(|line| line.contains('…')),
            "折行而不是截断：{body:?}"
        );
    }

    /// 带旁注行号的正文折行时，续行要留在行号右边（用户要求），不能落回行首。
    #[test]
    fn numbered_body_keeps_the_continuation_right_of_the_gutter() {
        let long = "乙".repeat(80);
        let state = state_with_named_tool(
            "Edit_file",
            json!({"path": "a.txt", "old_text": "旧行", "new_text": long}),
            "替换 1 处",
        );
        let rendered = plain(&display_lines(&state, 40));
        let gutter = rendered
            .iter()
            .find(|line| line.contains('│'))
            .expect("应有旁注行号");
        let gutter_column = gutter
            .chars()
            .position(|ch| ch == '│')
            .expect("旁注行号带竖线");
        // 该变更行的显示行（首行 + 续行）：内容列必须一致，且都落在行号右边。
        let rows: Vec<&String> = rendered.iter().filter(|line| line.contains('乙')).collect();
        assert!(rows.len() > 1, "长行应当折行：{rendered:?}");
        let columns: Vec<usize> = rows
            .iter()
            .map(|row| {
                row.chars()
                    .position(|ch| ch == '乙')
                    .unwrap_or_else(|| panic!("应当有内容：{rendered:?}"))
            })
            .collect();
        assert!(
            columns.iter().all(|column| *column == columns[0]),
            "折行各段的内容列应一致：{rendered:?}"
        );
        assert!(
            columns[0] > gutter_column,
            "内容应落在行号右边（行号在第 {gutter_column} 列，内容在第 {} 列）：{rendered:?}",
            columns[0]
        );
        // 折行不丢字：各段内容拼起来与原行等长。
        let content: String = rows
            .iter()
            .flat_map(|row| row.chars())
            .filter(|ch| *ch == '乙')
            .collect();
        assert_eq!(content, long, "折行不应丢字：{rendered:?}");
    }

    #[test]
    fn hit_test_maps_window_rows_to_tool_targets() {
        let mut state = state_with_tool(true, 9);
        let area = Rect::new(0, 0, 40, 30);
        let width = text_area(area).width;
        let total = display_lines(&state, width).len();
        let height = total;
        let hint_row = (0..height)
            .find(|row| {
                matches!(
                    hit_test(&state, area, 0, *row),
                    Some(LineHit::ToolHint { .. })
                )
            })
            .expect("提示行应可命中");
        assert_eq!(
            hit_test(&state, area, 0, hint_row),
            Some(LineHit::ToolHint {
                call_id: "c1".to_string()
            })
        );
        // 标题行在提示行之上第三行（标题 + 两行首部正文）。
        let title_row = hint_row - 3;
        assert_eq!(
            hit_test(&state, area, 0, title_row),
            Some(LineHit::ToolCard {
                call_id: "c1".to_string()
            })
        );
        assert_eq!(hit_test(&state, area, 0, height + 5), None, "越界无命中");

        // 展开态下卡片点击应触发收起；缩略态点击无效（与 Python `ToolDisclosure.on_click` 一致）。
        assert!(!state.collapse_tool("c1"), "缩略态没有可收起的卡片");
        state.expand_tool("c1");
        let hit = hit_test(&state, area, 0, title_row).expect("标题行命中");
        assert_eq!(
            hit,
            LineHit::ToolCard {
                call_id: "c1".to_string()
            }
        );
        assert!(state.collapse_tool("c1"), "展开态点击卡片应收起");
    }

    #[test]
    fn window_follows_bottom_until_scrolled_up() {
        let lines: Vec<DisplayLine> = (0..10)
            .map(|index| DisplayLine::plain(Line::raw(format!("行{index}"))))
            .collect();
        let bottom = texts(&window(&lines, 3, 0));
        assert_eq!(bottom, vec!["行7", "行8", "行9"]);
        let scrolled = texts(&window(&lines, 3, 2));
        assert_eq!(scrolled, vec!["行5", "行6", "行7"]);
        let over = texts(&window(&lines, 4, 99));
        assert_eq!(
            over,
            vec!["行0", "行1", "行2", "行3"],
            "滚到顶就停在最早的行"
        );
        assert!(texts(&window(&lines, 4, 6)) == vec!["行0", "行1", "行2", "行3"]);
        assert_eq!(window_range(10, 0, 0), (0, 0));
    }
    #[test]
    fn long_conversation_keeps_every_line_from_latest_to_earliest() {
        let mut state = AppState::new(
            "demo".to_string(),
            "m".to_string(),
            crate::args::ApprovalMode::Manual,
        );
        // 每条提示渲染成「空行 + 内容行」两行，再加记录流末尾一条空行。
        for index in 0..3000 {
            state.records.push(Record::Notice(format!("第 {index} 行")));
        }
        let lines = display_lines(&state, 80);
        assert_eq!(
            lines.len(),
            welcome_block_len(&state) + 3000 * 2 + 1,
            "不再有 2000 行显示上限"
        );
        assert_eq!(state.records.len(), 3000, "历史记录不得被裁剪");
        let text = plain(&lines);
        let joined = text.join("|");
        assert!(joined.contains("第 0 行"), "最早的记录也要保留");
        assert!(joined.contains("第 2999 行"), "最新的记录仍在显示");
    }

    #[test]
    fn tool_title_wraps_with_the_continuation_under_the_arguments() {
        // 用户要求：标题超宽要换行，续行对齐到参数起始列（`● bash ls -la` 的 `ls` 下面）。
        let state = state_with_named_tool(
            "bash",
            json!({"command": "ls -la /very/long/path/that/needs/more/room/than/thirty/columns"}),
            "",
        );
        let rows: Vec<String> = display_lines(&state, 30)
            .iter()
            .map(|line| {
                line.line
                    .spans
                    .iter()
                    .map(|span| span.content.to_string())
                    .collect::<String>()
            })
            .collect();
        let title = rows
            .iter()
            .position(|row| row.contains("bash"))
            .unwrap_or_else(|| panic!("应当有工具卡标题：{rows:?}"));
        let first = &rows[title];
        assert!(
            first.starts_with(" ● bash "),
            "首行带状态点与工具名：{first:?}"
        );
        assert!(!first.contains('…'), "不再用省略号截断：{first:?}");
        // 注意用显示宽度而不是字符下标：状态点 `●` 占两列。
        let argument_column = display_width(
            &first[..first
                .find("ls -la")
                .unwrap_or_else(|| panic!("首行应当带参数：{rows:?}"))],
        );
        assert!(argument_column > 3, "参数在状态点与工具名之后：{first:?}");
        let second = &rows[title + 1];
        let indent = second.len() - second.trim_start().len();
        assert_eq!(
            indent, argument_column,
            "续行缩进要对齐到参数起始列：{rows:?}"
        );
        assert!(
            second.trim_start().starts_with('/'),
            "续行接着参数文本：{second:?}"
        );
    }

    // ---- 分块增量缓存：正确性与增量性 --------------------------------------------

    /// 不走缓存的全量显示行（**只给下面对拍用**）。
    ///
    /// 与 `record_lines` 同源，因此「缓存结果 == 这里的结果」足以证明
    /// 增量重算没有漏掉任何一条记录的改动。
    fn display_lines_uncached(state: &AppState, width: u16) -> Vec<DisplayLine> {
        let mut lines: Vec<DisplayLine> = Vec::new();
        if state.welcome_logo_visible() {
            // 欢迎块永远在显示流最前面（与缓存里的排法一致）。
            lines.extend(welcome_logo_lines(state, width));
        }
        for index in 0..state.records.len() {
            lines.extend(record_lines(state, index, width));
        }
        if !state.records.is_empty() {
            lines.push(DisplayLine::plain(Line::raw("")));
        }
        lines
    }

    /// 单行 → `(文本, 命中目标)`：文本与交互一起对拍。
    fn snapshot(lines: &[DisplayLine]) -> Vec<(String, Option<LineHit>)> {
        lines
            .iter()
            .map(|line| (without_live_timers(&text_of(&line.line)), line.hit.clone()))
            .collect()
    }

    /// 把「实时耗时」换成占位符。
    ///
    /// 缓存快照与全量重算快照是先后两次调用，运行中的卡片耗时必然差几毫秒
    /// （`live_elapsed_seconds` 读的是墙钟），这不是缓存错位。
    fn without_live_timers(text: &str) -> String {
        use std::sync::OnceLock;
        static TIMER: OnceLock<regex::Regex> = OnceLock::new();
        let pattern = TIMER.get_or_init(|| {
            regex::Regex::new(r"\d+(?:\.\d+)?(?:ms|s)|\d+m \d+s").expect("耗时正则")
        });
        pattern.replace_all(text, "<t>").to_string()
    }

    /// 断言增量缓存与「从零重算」逐行一致。
    fn assert_cache_matches(state: &AppState, width: u16, label: &str) {
        let cached = snapshot(&display_lines(state, width));
        let fresh = snapshot(&display_lines_uncached(state, width));
        assert_eq!(cached.len(), fresh.len(), "行数不一致（{label}）");
        for (index, (left, right)) in cached.iter().zip(fresh.iter()).enumerate() {
            assert_eq!(left, right, "第 {index} 行不一致（{label}）");
        }
    }

    fn cache_rebuilds(state: &AppState) -> usize {
        state.conversation_cache().borrow().rebuilds
    }

    /// 长会话的记录与显示块都完整保留，不随着滚动或绘制被裁掉。
    #[test]
    fn long_history_is_kept_in_full_and_matches_a_fresh_rebuild() {
        let mut state = AppState::new(
            "prj".to_string(),
            "m".to_string(),
            crate::args::ApprovalMode::Manual,
        );
        for index in 0..6000 {
            state
                .records
                .push(Record::Notice(format!("第 {index} 条提示")));
        }
        state.touch_conversation();

        let lines = display_lines(&state, 60);
        let welcome = welcome_block_len(&state);
        assert_eq!(lines.len(), welcome + 6000 * 2 + 1);
        assert_eq!(state.records.len(), 6000, "records 不应再被裁剪");
        assert_eq!(
            state.conversation_cache().borrow().chunks.len(),
            state.records.len(),
            "缓存块与记录一一对应，全部保留"
        );
        assert_cache_matches(&state, 60, "长历史");

        // 滚到顶先看到欢迎块（它是显示流的第一块），再往下是最早的记录；贴底是最新一条。
        let top = visible_window(&state, 60, 12, usize::MAX);
        assert_eq!(top.start, 0);
        assert!(
            top.lines
                .iter()
                .any(|line| text_of(&line.line).contains("██████")),
            "显示流最上面是欢迎 Logo"
        );
        let total = display_line_count(&state, 60);
        let earliest = visible_window(&state, 60, 12, total - 12 - welcome);
        assert_eq!(earliest.start, welcome);
        assert!(
            text_of(&earliest.lines[1].line).ends_with("第 0 条提示"),
            "最早一条记录紧跟在欢迎块之后：{:?}",
            text_of(&earliest.lines[1].line)
        );
        let bottom = visible_window(&state, 60, 12, 0);
        assert!(
            text_of(&bottom.lines[10].line).ends_with("第 5999 条提示"),
            "贴底是最新一条记录：{:?}",
            text_of(&bottom.lines[10].line)
        );
    }

    fn running_tool_state() -> AppState {
        let mut state = AppState::new(
            "prj".to_string(),
            "m".to_string(),
            crate::args::ApprovalMode::Manual,
        );
        state.begin_turn(
            "t1".to_string(),
            "跑工具".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state
    }

    /// 超讨缩略阀值的工具输出：展开/收起真的会改变显示行。
    fn long_output() -> String {
        (1..=20)
            .map(|index| format!("第 {index} 行输出\n"))
            .collect()
    }

    /// 把真实会话里会出现的状态变化走一遍，每一步都对拍缓存与全量重算。
    ///
    /// 这个用例是增量失效的**总闸**：任何一个变更点忘了打脏标记，
    /// 下一次取行时缓存就会与真实内容不一致，在这里被拓出来。
    #[test]
    fn cache_matches_a_full_rebuild_across_every_mutation() {
        use omnicrawl_ipc::bridge::{
            HostEvent, SubagentEventPayload, TextPayload, TodoUpdatePayload,
            ToolCallArgumentsPayload, ToolCallStartedPayload, ToolEventPayload,
            ToolOutputCompressionPayload, ToolStartedPayload,
        };
        let now = Instant::now();
        let width = 64u16;
        let mut state = AppState::new(
            "prj".to_string(),
            "m".to_string(),
            crate::args::ApprovalMode::Manual,
        );

        // 空会话首屏的静态欢迎 Logo（字形不再逐帧替换，转场只在渲染层做遮罩）。
        assert_cache_matches(&state, width, "空会话 Logo");

        state.begin_turn(
            "t1".to_string(),
            "第一个问题".to_string(),
            Vec::new(),
            Vec::new(),
        );
        assert_cache_matches(&state, width, "begin_turn");

        for chunk in ["第一段", "**加粗**", " `code`"] {
            state.apply(
                &HostEvent::Delta(TextPayload {
                    text: chunk.to_string(),
                }),
                now,
            );
            assert_cache_matches(&state, width, "正文流式追加");
        }
        for chunk in ["想一下", "再想想"] {
            state.apply(
                &HostEvent::ReasoningDelta(TextPayload {
                    text: chunk.to_string(),
                }),
                now,
            );
            assert_cache_matches(&state, width, "思考流式追加");
        }

        // 思考段展开/收起，以及「思考显示」开关（会整段增删行）。
        state.toggle_reasoning_expanded(1);
        assert_cache_matches(&state, width, "展开思考");
        state.toggle_reasoning_expanded(1);
        assert_cache_matches(&state, width, "收起思考");
        let with_thinking = snapshot(&display_lines(&state, width));
        state.set_show_thinking(false);
        let hidden = snapshot(&display_lines(&state, width));
        assert_cache_matches(&state, width, "关闭思考显示");
        assert!(
            hidden.len() < with_thinking.len(),
            "关闭思考显示应当真的少掉思考段（否则这条用例是空的）"
        );
        state.set_show_thinking(true);
        let shown = snapshot(&display_lines(&state, width));
        assert_cache_matches(&state, width, "开启思考显示");
        assert_eq!(shown, with_thinking, "重新开启应当完全回到原样");

        // 折叠开关：默认折叠，关掉后每段思考整段铺开（行更多），开关可来回切。
        state.set_thinking_collapsed(false);
        assert_cache_matches(&state, width, "展开全部思考");
        let unfolded = snapshot(&display_lines(&state, width));
        assert!(
            unfolded.len() >= shown.len(),
            "关掉折叠不该反而变少（否则这条用例是空的）"
        );
        state.set_thinking_collapsed(true);
        assert_cache_matches(&state, width, "恢复折叠");
        assert_eq!(
            snapshot(&display_lines(&state, width)),
            shown,
            "恢复折叠应当回到原样"
        );

        // 工具调用的整条生命周期。
        let call = omnicrawl_core::ToolCall {
            name: "bash".to_string(),
            arguments: json!({"command": "pytest -q"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            id: "c1".to_string(),
            function_name: "bash".to_string(),
        };
        state.apply(
            &HostEvent::ToolCallStarted(ToolCallStartedPayload {
                call_id: "c1".to_string(),
                tool: "bash".to_string(),
            }),
            now,
        );
        assert_cache_matches(&state, width, "工具调用立卡");
        for delta in ["{\"command\":", " \"pytest\""] {
            state.apply(
                &HostEvent::ToolCallArguments(ToolCallArgumentsPayload {
                    call_id: "c1".to_string(),
                    delta: delta.to_string(),
                }),
                now,
            );
            assert_cache_matches(&state, width, "参数逐段到达");
        }
        state.apply(
            &HostEvent::ToolStarted(ToolStartedPayload {
                step: 1,
                call: call.clone(),
            }),
            now,
        );
        assert_cache_matches(&state, width, "工具开始执行");
        state.apply(
            &HostEvent::ToolOutputUpdate(ToolEventPayload {
                call: call.clone(),
                result: omnicrawl_core::ToolResult {
                    ok: true,
                    output: "一半输出\n".to_string(),
                    full_output: String::new(),
                    error_code: None,
                    retryable: false,
                },
            }),
            now,
        );
        assert_cache_matches(&state, width, "工具输出增量");
        state.apply(
            &HostEvent::ToolOutputCompression(ToolOutputCompressionPayload {
                call_id: "c1".to_string(),
                tool: "bash".to_string(),
                phase: "started".to_string(),
                before_chars: 0,
                after_chars: 0,
                output: String::new(),
                error: String::new(),
            }),
            now,
        );
        assert_cache_matches(&state, width, "压缩开始");
        state.apply(
            &HostEvent::ToolOutputCompression(ToolOutputCompressionPayload {
                call_id: "c1".to_string(),
                tool: "bash".to_string(),
                phase: "finished".to_string(),
                before_chars: 4096,
                after_chars: 120,
                output: long_output(),
                error: String::new(),
            }),
            now,
        );
        assert_cache_matches(&state, width, "压缩完成（正文被替换）");
        state.apply(
            &HostEvent::ToolFinished(ToolEventPayload {
                call: call.clone(),
                result: omnicrawl_core::ToolResult {
                    ok: true,
                    output: long_output(),
                    full_output: String::new(),
                    error_code: None,
                    retryable: false,
                },
            }),
            now,
        );
        assert_cache_matches(&state, width, "工具收口");

        // 工具卡展开/收起：正文确实超过缩略阀值，两态的行数与提示行都不同。
        let collapsed = snapshot(&display_lines(&state, width));
        state.expand_tool("c1");
        assert_cache_matches(&state, width, "展开工具卡");
        assert_ne!(
            collapsed,
            snapshot(&display_lines(&state, width)),
            "展开工具卡必须真的改变显示行（否则这条用例是空的）"
        );
        state.collapse_tool("c1");
        assert_cache_matches(&state, width, "收起工具卡");

        // 监视器批次、系统提示、会话区提示（协议 `turn.notice`）。
        state.push_monitor_batch("m1", "running", "第一行\n第二行".to_string());
        assert_cache_matches(&state, width, "监视器批次");
        // 同一任务的后续批次归并进同一张卡：它记录的行在中间被就地改写（状态行）
        // 又在尾部追加（事件行），缓存必须从这张卡起重算、不能只补尾部。
        state.push_monitor_batch("m1", "completed", "第三行\n第四行".to_string());
        assert_cache_matches(&state, width, "监视器批次归并");
        assert_eq!(
            state
                .records
                .iter()
                .filter(
                    |record| matches!(record, Record::Tool(card) if card.call_id == "monitor:m1")
                )
                .count(),
            1,
            "同一任务只占一张卡：{:?}",
            state.records
        );
        state.notice("一句系统提示".to_string());
        assert_cache_matches(&state, width, "系统提示");
        state.apply(
            &HostEvent::Notice(omnicrawl_ipc::bridge::MessagePayload {
                message: "检测到 1 处疑似畸形脱敏占位符，已按原样保留。".to_string(),
            }),
            now,
        );
        assert_cache_matches(&state, width, "会话区提示");

        // 任务清单（画在输入块，但同一帧里不能把会话块带脏）。
        state.apply(
            &HostEvent::TodoUpdate(TodoUpdatePayload {
                todos: json!([
                    {"id": "1", "content": "第一步", "status": "completed"},
                    {"id": "2", "content": "第二步", "status": "pending"},
                ]),
            }),
            now,
        );
        assert_cache_matches(&state, width, "任务清单更新");

        // 子代理：首个事件开窗口并在消息流留一行受理提示，后续事件只进流水。
        for (name, status) in [
            ("subagent.task.queued", "queued"),
            ("subagent.task.started", "running"),
            ("subagent.task.completed", "completed"),
        ] {
            state.apply(
                &HostEvent::SubagentEvent(SubagentEventPayload {
                    name: name.to_string(),
                    payload: json!({
                        "task_id": "t1",
                        "batch_id": "b1",
                        "agent_type": "reviewer",
                        "description": "审查",
                        "status": status,
                    }),
                }),
                now,
            );
            assert_cache_matches(&state, width, "子代理窗口受理提示");
        }
        // 过程事件只进窗口流水，消息流不再变化。
        for name in [
            "subagent.turn.text",
            "subagent.tool.started",
            "subagent.tool.completed",
        ] {
            state.apply(
                &HostEvent::SubagentEvent(SubagentEventPayload {
                    name: name.to_string(),
                    payload: json!({
                        "task_id": "t2",
                        "batch_id": "b2",
                        "agent_type": "reviewer",
                        "text": "子代理说了一句话",
                        "tool": "git",
                        "arguments": {"action": "status"},
                        "ok": true,
                        "duration_seconds": 0.5,
                        "output": "输出第一行\n输出第二行",
                    }),
                }),
                now,
            );
            assert_cache_matches(&state, width, "子代理窗口受理提示");
        }

        // 活跃卡片的活动耗时：每帧重算也不允许跑偏。
        state.apply(
            &HostEvent::ToolCallStarted(ToolCallStartedPayload {
                call_id: "c2".to_string(),
                tool: "read".to_string(),
            }),
            now,
        );
        state.tick_activity();
        assert_cache_matches(&state, width, "运行中卡片的活动耗时");

        // 滚动与拖选：只换窗口/加高亮，不能影响显示行本身。
        for delta in [-3isize, 5, -1] {
            state.scroll_by(delta);
            assert_cache_matches(&state, width, "滚动");
        }
        state.begin_selection(1, 0);
        state.extend_selection(3, 5);
        assert_cache_matches(&state, width, "拖选");
        state.clear_selection();
        assert_cache_matches(&state, width, "清选区");

        // 宽度变化会改变全部软折行结果：缓存必须整体重算。
        for width in [40u16, 100, 40, 20, 72] {
            assert_cache_matches(&state, width, "宽度变化");
        }
        let width = 72u16;

        // 回合结束（清侧信道 + 收口运行中的卡片 + 可选暂停提示）。
        state.apply(
            &HostEvent::TurnFinished(omnicrawl_ipc::bridge::TurnFinishedPayload {
                turn_id: "t1".to_string(),
                final_text: "最后一句话".to_string(),
                reasoning: String::new(),
                model_turns: 1,
                tool_calls: 1,
                paused: true,
                post_compaction_context_tokens: None,
            }),
            now,
        );
        assert_cache_matches(&state, width, "回合结束");

        // 流回滚会把最后一条正文整段抽掉。
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "半截".to_string(),
            }),
            now,
        );
        assert_cache_matches(&state, width, "回滚前补一段正文");
        state.apply(&HostEvent::StreamRollback, now);
        assert_cache_matches(&state, width, "流回滚");

        // 直接改 `records`（宿主里也有这样的写法）：缓存要靠长度自己发现追加。
        state
            .records
            .push(Record::Assistant("直接压进去的正文".to_string()));
        assert_cache_matches(&state, width, "直接追加记录");
        // 直接截断（不经过任何打脏 API）：行数与总长都要跟着收。
        state.records.truncate(2);
        assert_cache_matches(&state, width, "直接截断记录");

        // 回合失败。
        state.fail_turn("回合失败".to_string());
        assert_cache_matches(&state, width, "回合失败");

        // 回放历史 / 回放事件（整体重建）。
        state.replay_history(&[
            json!({"role": "user", "content": "历史里的问题"}),
            json!({
                "role": "assistant",
                "content": "历史里的回答"
            }),
        ]);
        assert_cache_matches(&state, width, "回放历史");
        state.replay_events(&[
            json!({"type": "user_message", "payload": {"content": "事件里的问题"}}),
            json!({"type": "assistant_message", "payload": {"content": "事件里的回答"}}),
        ]);
        assert_cache_matches(&state, width, "回放事件");

        // 清空（`Ctrl+L` / `/new` 的路径）。
        state.records.clear();
        state.touch_conversation();
        assert_cache_matches(&state, width, "清空会话");
    }

    /// 性能约定：缓存只在真的变脏时才重算，而且流式追加只重算**最后一条**记录。
    ///
    /// 这是「长会话也不卡」的根据：若哪天有人把水位退化成「每次整块失效」，
    /// 这里会直接失败。
    #[test]
    fn cache_recomputes_only_the_stale_records() {
        let mut state = running_tool_state();
        for index in 0..8 {
            state.notice(format!("第 {index} 行"));
        }
        state.touch_conversation();
        let _ = display_lines(&state, 60);
        let baseline = cache_rebuilds(&state);
        assert_eq!(
            baseline,
            state.records.len(),
            "首次渲染把每条记录各算了一遍"
        );

        // 内容没变时反复取行/取窗口：一次都不该重算。
        for _ in 0..50 {
            let _ = display_lines(&state, 60);
            let _ = visible_window(&state, 60, 20, 0);
            let _ = display_line_count(&state, 60);
        }
        assert_eq!(cache_rebuilds(&state), baseline, "空转刷新不应触发重算");

        // 流式追加正文：只重算最后一条记录。
        state.begin_turn(
            "t2".to_string(),
            "第二个问题".to_string(),
            Vec::new(),
            Vec::new(),
        );
        let _ = display_lines(&state, 60);
        let after_turn = cache_rebuilds(&state);
        assert_eq!(after_turn - baseline, 1, "追加记录只补算新记录");
        for _ in 0..20 {
            state.apply(
                &omnicrawl_ipc::HostEvent::Delta(omnicrawl_ipc::bridge::TextPayload {
                    text: "片".to_string(),
                }),
                Instant::now(),
            );
            let _ = display_lines(&state, 60);
        }
        assert_eq!(
            cache_rebuilds(&state) - after_turn,
            20,
            "每片正文只应重算一条记录"
        );

        // 宽度变了才整块重算。
        let before = cache_rebuilds(&state);
        let _ = display_lines(&state, 41);
        assert_eq!(cache_rebuilds(&state) - before, state.records.len());
    }

    /// 两万条记录的长会话：全部保留，滚动条能从最新滚到最初，且缓存与全量重算一致。
    #[test]
    fn long_history_navigates_from_latest_to_earliest_without_pruning() {
        let mut state = AppState::new(
            "prj".to_string(),
            "m".to_string(),
            crate::args::ApprovalMode::Manual,
        );
        for index in 0..20_000 {
            state.records.push(Record::Notice(format!("第 {index} 行")));
        }
        state.touch_conversation();
        let window = visible_window(&state, 80, 12, 0);
        let welcome = welcome_block_len(&state);
        assert_eq!(
            window.total,
            welcome + 20_000 * 2 + 1,
            "总行数是完整历史 + 顶部欢迎块"
        );

        let cache = state.conversation_cache().borrow();
        let cached_lines: usize = cache.chunks.iter().map(Vec::len).sum();
        assert_eq!(cached_lines, 20_000 * 2, "所有记录块都保留");
        assert_eq!(cache.chunks.len(), state.records.len());
        drop(cache);

        assert_cache_matches(&state, 80, "两万行历史");
        let top = visible_window(&state, 80, 12, usize::MAX);
        assert_eq!(top.start, 0, "滚到顶落在显示行 0");
        assert!(
            top.lines
                .iter()
                .any(|line| text_of(&line.line).contains("██████")),
            "滚到顶先是欢迎块（可上滑回看）"
        );
        let earliest = visible_window(&state, 80, 12, window.total - 12 - welcome);
        assert_eq!(earliest.start, welcome);
        assert_eq!(
            text_of(&earliest.lines[0].line),
            "",
            "第一条记录前的分隔空行"
        );
        assert!(
            text_of(&earliest.lines[1].line).ends_with("第 0 行"),
            "欢迎块之后能看到最早的一行：{:?}",
            text_of(&earliest.lines[1].line)
        );
        let bottom = visible_window(&state, 80, 12, 0);
        assert!(
            text_of(&bottom.lines[10].line).ends_with("第 19999 行"),
            "贴底是最新一行：{:?}",
            text_of(&bottom.lines[10].line)
        );
    }

    /// 长历史继续追加记录 / 流式增量：只重算新增或最后一条，不整块重来。
    #[test]
    fn appending_to_a_long_history_only_rebuilds_the_new_tail() {
        let mut state = AppState::new(
            "prj".to_string(),
            "m".to_string(),
            crate::args::ApprovalMode::Manual,
        );
        for index in 0..6000 {
            state.records.push(Record::Notice(format!("第 {index} 行")));
        }
        state.touch_conversation();
        assert_cache_matches(&state, 80, "长历史首次");
        let before = cache_rebuilds(&state);

        // 追加一条：只重算这一条。
        state.notice("追加".to_string());
        assert_cache_matches(&state, 80, "追加后");
        assert_eq!(
            cache_rebuilds(&state) - before,
            1,
            "追加只应重算新增的那一条记录"
        );

        // 流式增量同样只碰最后一条。
        state.begin_turn(
            "t2".to_string(),
            "又一个问题".to_string(),
            Vec::new(),
            Vec::new(),
        );
        let after_turn = cache_rebuilds(&state);
        for _ in 0..5 {
            state.apply(
                &omnicrawl_ipc::HostEvent::Delta(omnicrawl_ipc::bridge::TextPayload {
                    text: "片".to_string(),
                }),
                Instant::now(),
            );
            assert_cache_matches(&state, 80, "流式追加");
        }
        assert_eq!(
            cache_rebuilds(&state) - after_turn,
            6,
            "每片正文只重算最后一条记录（另有回合开始时的那条用户消息）"
        );
    }

    /// 可见窗口只复制窗口高的那几行，二分定位落在窗口的起始块。
    #[test]
    fn visible_window_copies_only_the_screenful() {
        let mut state = AppState::new(
            "prj".to_string(),
            "m".to_string(),
            crate::args::ApprovalMode::Manual,
        );
        for index in 0..3000 {
            state.records.push(Record::Notice(format!("第 {index} 行")));
        }
        state.touch_conversation();
        let window = visible_window(&state, 80, 12, 0);
        let welcome = welcome_block_len(&state);
        assert_eq!(window.lines.len(), 12);
        assert_eq!(window.total, welcome + 3000 * 2 + 1);
        assert!(
            text_of(&window.lines[10].line).ends_with("第 2999 行"),
            "贴底时窗口倒数第二行是最新一条记录：{:?}",
            text_of(&window.lines[10].line)
        );
        assert_eq!(
            text_of(&window.lines[11].line),
            "",
            "最后一行是记录流末尾的空行"
        );
        // 窗中段：二分定位到覆盖起始行的那一块。
        let middle = visible_window(&state, 80, 12, 3000);
        assert_eq!(middle.lines.len(), 12);
        assert_eq!(
            middle.start,
            welcome + 3000 * 2 + 1 - 3000 - 12
        );
        assert!(
            text_of(&middle.lines[0].line).ends_with("第 1494 行"),
            "中段窗口首行是第 1494 条记录正文：{:?}",
            text_of(&middle.lines[0].line)
        );
        // 滚到顶：窗口最上面是欢迎块（随显示流一起滚动），下面接最早的历史行。
        let top = visible_window(&state, 80, 12, usize::MAX);
        assert_eq!(top.start, 0);
        assert!(
            top.lines
                .iter()
                .any(|line| text_of(&line.line).contains("██████")),
            "滚到顶先看到欢迎块"
        );
        let earliest = visible_window(&state, 80, 12, window.total - 12 - welcome);
        assert_eq!(earliest.start, welcome);
        assert_eq!(text_of(&earliest.lines[0].line), "");
        assert!(
            text_of(&earliest.lines[1].line).ends_with("第 0 行"),
            "欢迎块之后是最早一条记录：{:?}",
            text_of(&earliest.lines[1].line)
        );
    }
}

#[cfg(test)]
mod scrollbar_tests {
    use super::{scroll_offset_for_row, scrollbar_column, scrollbar_layout};
    use crate::args::ApprovalMode;
    use crate::state::{AppState, Record};
    use ratatui::layout::Rect;

    fn state_with_lines(count: usize) -> AppState {
        let mut state = AppState::new("项目".to_string(), "模型".to_string(), ApprovalMode::Manual);
        for index in 0..count {
            state.records.push(Record::Assistant(format!("行{index}")));
        }
        state
    }

    #[test]
    fn scrollbar_column_sits_on_the_right_edge() {
        assert_eq!(scrollbar_column(Rect::new(0, 0, 40, 10)), Some(39));
        // 太窄时干脆没有滚动条（与 `text_area` 的预留规则一致）。
        assert_eq!(scrollbar_column(Rect::new(0, 0, 2, 10)), None);
    }

    #[test]
    fn dragging_the_scrollbar_maps_rows_to_offsets() {
        let state = state_with_lines(40);
        let area = Rect::new(0, 0, 40, 10);
        let top = scroll_offset_for_row(&state, area, 0).expect("顶部");
        let middle = scroll_offset_for_row(&state, area, 4).expect("中部");
        let bottom = scroll_offset_for_row(&state, area, 9).expect("底部");
        assert_eq!(bottom, 0, "拖到底 = 贴底跟随最新记录");
        assert!(top > 0, "拖到顶要能往回翻");
        assert!(
            bottom < middle && middle < top,
            "拖动应当单调：bottom={bottom} middle={middle} top={top}"
        );
        // 内容装得下时任何位置都是 0（不产生假滚动）。
        // 显示流顶部常驻欢迎块（12 行），这里用更高的文本区验证「装得下」。
        let short = state_with_lines(2);
        let tall = Rect::new(0, 0, 40, 30);
        assert_eq!(scroll_offset_for_row(&short, tall, 0), Some(0));
    }

    #[test]
    fn long_history_scrollbar_reaches_both_ends() {
        let state = state_with_lines(2000);
        let area = Rect::new(0, 0, 40, 10);
        let total = super::display_line_count(&state, super::text_area(area).width);
        let layout = scrollbar_layout(&state, area).expect("长会话应当有滚动条");
        assert_eq!(layout.max_offset, total - area.height as usize);

        let top = scroll_offset_for_row(&state, area, 0).expect("顶部");
        let bottom = scroll_offset_for_row(&state, area, 9).expect("底部");
        assert_eq!(top, layout.max_offset, "顶行能精确到达最早的显示行");
        assert_eq!(bottom, 0, "底行能精确贴底跟随最新记录");
        assert_eq!(layout.thumb_row(top), area.y, "看最早时滑块在顶行");
        assert_eq!(
            layout.thumb_row(bottom),
            area.y + area.height - 1,
            "贴底时滑块在底行"
        );
        assert!(layout.hit_thumb(top, layout.thumb_row(top)));
        assert!(layout.hit_thumb(bottom, layout.thumb_row(bottom)));
    }

    #[test]
    fn grabbing_the_thumb_does_not_jump_and_release_reaches_ends() {
        let state = state_with_lines(2000);
        let area = Rect::new(0, 0, 40, 10);
        let layout = scrollbar_layout(&state, area).expect("长会话应当有滚动条");
        let max = layout.max_offset;
        // 取一个会因「按落点反推」而被量化跳走的中间偏移。
        let anchor = max / 2 + 123;
        let thumb = layout.thumb_row(anchor);
        assert!(layout.hit_thumb(anchor, thumb), "锚点应当落在滑块上");

        // 抓住滑块不按就不动：同一行拖回原处也精确回到原偏移，不漂移。
        assert_eq!(layout.drag_scroll(thumb, anchor, thumb), anchor);
        let moved = layout.drag_scroll(thumb, anchor, thumb + 1);
        assert!(moved < anchor, "向下拖应看更新的内容");

        // 拖到轨道两端（哪怕鼠标继续拖出文本区上下边界）都能精确到首尾。
        assert_eq!(layout.drag_scroll(thumb, anchor, 0), max);
        assert_eq!(layout.drag_scroll(thumb, anchor, 9), 0);
        assert_eq!(layout.drag_scroll(thumb, anchor, u16::MAX), 0);
    }

    #[test]
    fn scrollbar_requires_room_to_move() {
        assert!(super::ScrollbarLayout::new(0, 1, 5).is_none());
        let layout = super::ScrollbarLayout::new(0, 2, 5).unwrap();
        assert_eq!(layout.scroll_for_row(0), 3);
        assert_eq!(layout.scroll_for_row(1), 0);
    }

    #[test]
    fn grabbing_any_part_of_a_tall_thumb_preserves_the_offset() {
        let layout = super::ScrollbarLayout::new(5, 12, 24).unwrap();
        assert_eq!(layout.thumb_height, 6);
        let top = layout.thumb_row(6);
        for grab in 0..layout.thumb_height {
            let row = top + grab;
            assert!(layout.hit_thumb(6, row));
            assert_eq!(layout.drag_scroll(row, 6, row), 6);
            assert_eq!(layout.drag_scroll(row, 6, row + 1), 4);
            assert_eq!(layout.drag_scroll(row, 6, 5), 12);
            assert_eq!(layout.drag_scroll(row, 6, 16), 0);
        }
    }

    #[test]
    fn scrollbar_math_does_not_overflow_on_very_long_history() {
        // 极端长的历史用 u128 做乘除，不触发整数溢出。
        let layout = super::ScrollbarLayout::new(0, 10, usize::MAX).expect("有滚动条");
        let max = layout.max_offset;
        assert!(max > 0);
        assert_eq!(layout.scroll_for_row(0), max);
        assert_eq!(layout.scroll_for_row(9), 0);
        let mid = layout.scroll_for_row(4);
        assert!(mid > 0 && mid < max);
        assert_eq!(layout.drag_scroll(layout.thumb_row(mid), mid, 0), max);
        assert_eq!(layout.drag_scroll(layout.thumb_row(mid), mid, 9), 0);
    }
}
