//! Markdown → 样式文本（对映 Python 侧 Rich `Markdown` 的渲染）。
//!
//! Python 用 `rich.markdown.Markdown`（RichMarkdown）把 AI 回复与思考内容渲染成带样式的
//! 行；Rust 侧用 `pulldown-cmark` 解析 CommonMark 事件流，再映射到与本项目同族的样式串。
//! Rich 的 Markdown 主题细节（各段的精确色值、标题色相）不复刻，取色沿用主题令牌，
//! 差异记录在 crate README。

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use unicode_width::UnicodeWidthChar;

use super::highlight::{highlight_line, ScanState};
use crate::ui::fullscreen::terminal::theme::{ACCENT_AMBER, ACCENT_CYAN, ACCENT_WHITE, REASONING_BACKGROUND};
use crate::ui::fullscreen::text::StyledText;

/// 行内代码：青色前景 + 代码块同款灰底（Rich 默认 `markdown.code` 为青底黑字同族）。
fn inline_code_style() -> String {
    format!("cyan on {REASONING_BACKGROUND}")
}

/// 代码块：整块灰色背景（与思考区视觉一致）。
fn code_block_style() -> String {
    format!("on {REASONING_BACKGROUND}")
}

/// 有序列表序号宽度对齐用不到补白，直接 `N. ` 前缀；无序用 `• `。
const BULLET: &str = "• ";
const LIST_INDENT: &str = "  ";
/// 分隔线字形：知道可用列宽时铺满整行，不知道时给固定 16 列。
const RULE_GLYPH: char = '─';
const RULE_WIDTH: usize = 16;
const RULE_MIN_WIDTH: usize = 8;
const RULE_MAX_WIDTH: usize = 200;
const QUOTE_PREFIX: &str = "│ ";
/// 表格框线字形：单线框四角、接头与竖线；横线沿用 [`RULE_GLYPH`]。
const TABLE_BAR: &str = "│";
const TABLE_TOP: [char; 3] = ['┌', '┬', '┐'];
const TABLE_MIDDLE: [char; 3] = ['├', '┼', '┤'];
const TABLE_BOTTOM: [char; 3] = ['└', '┴', '┘'];
/// 单元格左右各留的空白列数；窄屏连最小列宽都放不下时先去它。
const TABLE_PADDING: usize = 1;
/// 收紧后的单列最小内容宽度（不含内边距与框线）。
const TABLE_MIN_COLUMN: usize = 2;
const TASK_DONE: &str = "☑ ";
const TASK_TODO: &str = "☐ ";

fn char_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

fn text_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// 宽字符（CJK/全角）：两侧都是宽字符时段内换行不插空格（与 GitHub、富文本排版一致）。
fn is_wide(ch: char) -> bool {
    char_width(ch) >= 2
}

/// 分隔线：`width` 为可用列宽，`usize::MAX` 表示宽度未知。
fn rule_line(width: usize) -> String {
    let columns = match width {
        usize::MAX => RULE_WIDTH,
        columns => columns.clamp(RULE_MIN_WIDTH, RULE_MAX_WIDTH),
    };
    RULE_GLYPH.to_string().repeat(columns)
}

/// 行首结构前缀的单个词元：引用竖线、无序圆点、任务框、有序序号（`12. `）。
fn structure_token(text: &str) -> Option<(&str, &str)> {
    for token in [QUOTE_PREFIX, BULLET, TASK_DONE, TASK_TODO] {
        if let Some(tail) = text.strip_prefix(token) {
            return Some((token, tail));
        }
    }
    let digits = text.len() - text.trim_start_matches(|ch: char| ch.is_ascii_digit()).len();
    if digits > 0 {
        if let Some(tail) = text[digits..].strip_prefix(". ") {
            return Some((&text[..digits + 2], tail));
        }
    }
    None
}

/// 一行的续行缩进列数（见 [`continuation_prefix`]）。
pub fn hanging_indent(text: &str) -> usize {
    text_width(&continuation_prefix(text))
}

/// 渲染后的一行是否是代码块正文（整行带灰底、且不是行内代码）。
///
/// 代码里的 `• ` 或 `1. ` 是内容，不是列表标记，不能据此给它加悬挂缩进。
/// 行内代码的样式也是「青字 + 同一块灰底」，所以必须排除只有 `cyan` 前景的那一种，
/// 否则「以行内代码开头」的列表项会被误判成代码行而丢掉悬挂缩进。
pub fn is_code_line(line: &StyledText) -> bool {
    line.spans().first().is_some_and(|span| {
        span.style.contains(REASONING_BACKGROUND) && !span.style.contains("cyan")
    })
}

/// 续行前缀：引用竖线原样保留，列表标记与序号换成等宽空白。
///
/// 折行后的续行必须停在同一缩进列上，否则引用的竖线与列表的悬挂缩进会在折行处断掉。
pub fn continuation_prefix(text: &str) -> String {
    let mut prefix = String::new();
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start_matches(' ');
        prefix.push_str(&rest[..rest.len() - trimmed.len()]);
        let Some((token, tail)) = structure_token(trimmed) else {
            break;
        };
        if token == QUOTE_PREFIX {
            prefix.push_str(QUOTE_PREFIX);
        } else {
            prefix.push_str(&" ".repeat(text_width(token)));
        }
        rest = tail;
    }
    prefix
}

/// 标题样式：H1 黄、H2 青、H3 及以下白，均加粗。
///
/// 颜色走主题令牌，不写字面色名：令牌换成真彩色时标题跟着换。
fn heading_style(level: HeadingLevel) -> &'static [&'static str] {
    match level {
        HeadingLevel::H1 => &["bold", ACCENT_AMBER],
        HeadingLevel::H2 => &["bold", ACCENT_CYAN],
        _ => &["bold", ACCENT_WHITE],
    }
}

/// 代码块：整块灰底，已知语言另外逐 token 着色（见 [`super::highlight`]）。
///
/// `scan` 在同一个代码块内跨行复用，用来承接块注释与三引号字符串。
fn push_code_block(
    rendered: &mut StyledText,
    text: &str,
    at_line_start: &mut bool,
    depth: usize,
    language: &str,
    scan: &mut ScanState,
) {
    let base = code_block_style();
    let indent = LIST_INDENT.repeat(depth);
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            rendered.push("\n", "");
            *at_line_start = true;
        }
        if !line.is_empty() {
            if !indent.is_empty() {
                rendered.push(&indent, &base);
            }
            for (piece, style) in highlight_line(language, line, scan, &base) {
                rendered.push(&piece, &style);
            }
            *at_line_start = false;
        }
    }
}

/// 把 Markdown 渲染成样式文本；换行只表达逻辑行，折行交给渲染层。
pub fn render_markdown(markdown: &str) -> StyledText {
    render_markdown_with_width(markdown, usize::MAX)
}

/// 同上，但知道可用列宽：分隔线按它铺满、表格按它分配列宽。
///
/// `width` 传 `usize::MAX` 表示宽度未知（分隔线给固定宽度、表格只按内容撑开）。
pub fn render_markdown_with_width(markdown: &str, width: usize) -> StyledText {
    let mut renderer = Renderer {
        width,
        ..Renderer::default()
    };
    renderer.run(markdown);
    renderer.finish()
}

/// 渲染器：跨事件累积的修饰符栈、列表栈、引用深度与表格缓冲。
struct Renderer {
    rendered: StyledText,
    modifiers: Vec<&'static str>,
    lists: Vec<Option<u64>>,
    counters: Vec<u64>,
    link_depth: usize,
    /// 当前打开的链接目标栈（Markdown 链接可嵌套）。
    link_urls: Vec<String>,
    in_code_block: bool,
    code_language: String,
    code_scan: ScanState,
    pending_prefix: Option<String>,
    quote_depth: usize,
    at_line_start: bool,
    /// 段内换行待定：是否补空格要看它的前后字符（见 [`Renderer::flush_soft_break`]）。
    pending_soft_break: bool,
    width: usize,
    table: Option<TableState>,
}

/// 表格累积：行 → 单元格 → 该单元格的样式文本。
#[derive(Default)]
struct TableState {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<StyledText>>,
    header_rows: usize,
    row: Vec<StyledText>,
    cell: Option<StyledText>,
    /// 表头单元格额外加粗。
    in_header: bool,
}

impl Default for Renderer {
    fn default() -> Self {
        Self {
            rendered: StyledText::new(),
            modifiers: Vec::new(),
            lists: Vec::new(),
            counters: Vec::new(),
            link_depth: 0,
            link_urls: Vec::new(),
            in_code_block: false,
            code_language: String::new(),
            code_scan: ScanState::default(),
            pending_prefix: None,
            quote_depth: 0,
            at_line_start: true,
            pending_soft_break: false,
            width: usize::MAX,
            table: None,
        }
    }
}

impl Renderer {
    fn run(&mut self, markdown: &str) {
        let mut options = Options::empty();
        options.insert(Options::ENABLE_STRIKETHROUGH);
        options.insert(Options::ENABLE_TASKLISTS);
        options.insert(Options::ENABLE_TABLES);

        for event in Parser::new_ext(markdown, options) {
            self.event(event);
        }
    }

    fn finish(mut self) -> StyledText {
        self.push_newline();
        self.rendered
    }

    /// 当前写入目标：表格单元格内写单元格，其余写整段输出。
    fn target(&mut self) -> &mut StyledText {
        match self.table.as_mut().and_then(|table| table.cell.as_mut()) {
            Some(cell) => cell,
            None => &mut self.rendered,
        }
    }

    /// 是否正在写表格单元格（单元格里没有引用竖线与软换行的位置）。
    fn in_cell(&self) -> bool {
        self.table.as_ref().is_some_and(|table| table.cell.is_some())
    }

    /// 结构块之间收行：同一行的内容不再重复换行。
    ///
    /// 表格单元格里没有「行」的概念（列宽由 [`render_table`] 统一排），直接跳过。
    fn push_newline(&mut self) {
        self.pending_soft_break = false;
        if self.at_line_start || self.in_cell() {
            return;
        }
        self.rendered.push("\n", "");
        self.at_line_start = true;
    }

    /// 空行：段落与块级元素之间留一行。
    fn push_blank_line(&mut self) {
        self.pending_soft_break = false;
        if self.in_cell() {
            return;
        }
        self.rendered.push("\n", "");
        self.at_line_start = true;
    }

    fn style(&self) -> String {
        let mut parts = self.modifiers.clone();
        if self.link_depth > 0 {
            parts.push("underline");
            parts.push("blue");
        }
        parts.join(" ")
    }

    /// 已输出正文的最后一个字符（判断软换行两侧是否为宽字符）。
    fn last_char(&self) -> Option<char> {
        let spans = match self.table.as_ref().and_then(|table| table.cell.as_ref()) {
            Some(cell) => cell.spans(),
            None => self.rendered.spans(),
        };
        spans.iter().rev().find_map(|span| span.text.chars().next_back())
    }

    /// 段内换行落定：两侧都是宽字符时不留空格，否则补一个空格。
    fn flush_soft_break(&mut self, next: Option<char>) {
        if !self.pending_soft_break {
            return;
        }
        self.pending_soft_break = false;
        let keep = match (self.last_char(), next) {
            (Some(left), Some(right)) => !(is_wide(left) && is_wide(right)),
            _ => true,
        };
        if keep {
            self.target().push(" ", "");
        }
    }

    /// 正文落盘：先补行首结构前缀（列表圆点/序号/任务框），表头单元格再加粗。
    fn push_text(&mut self, text: &str, style: &str) {
        if let Some(prefix) = self.pending_prefix.take() {
            let prefix_style = if self.table.is_some() { "" } else { style };
            self.target().push(&prefix, prefix_style);
        }
        let link = self.link_urls.last().cloned();
        // 非表格路径保持借用，不为每段正文多分配一个样式串。
        if self.table.as_ref().is_some_and(|table| table.in_header) {
            let header = format!("{style} bold").trim().to_string();
            self.target().push_link(text, &header, link.as_deref());
        } else {
            self.target().push_link(text, style, link.as_deref());
        }
        self.at_line_start = false;
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                if self.in_code_block {
                    let depth = self.quote_depth;
                    push_code_block(
                        &mut self.rendered,
                        &text,
                        &mut self.at_line_start,
                        depth,
                        &self.code_language,
                        &mut self.code_scan,
                    );
                    return;
                }
                self.flush_soft_break(text.chars().next());
                let style = self.style();
                if self.quote_depth > 0 && self.at_line_start && !self.in_cell() {
                    self.rendered
                        .push(&QUOTE_PREFIX.repeat(self.quote_depth), "dim");
                }
                self.push_text(&text, &style);
            }
            Event::Code(text) => {
                self.flush_soft_break(text.chars().next());
                self.push_text(&text, &inline_code_style());
            }
            Event::TaskListMarker(checked) => {
                let indent = LIST_INDENT.repeat(self.lists.len().saturating_sub(1));
                self.pending_prefix = Some(format!(
                    "{indent}{}",
                    if checked { TASK_DONE } else { TASK_TODO }
                ));
            }
            // CommonMark 把段内单换行当可折叠空白；是否补空格留到下一个字符到达时判定。
            Event::SoftBreak => self.pending_soft_break = true,
            Event::HardBreak => self.push_newline(),
            Event::Rule => {
                self.push_newline();
                let rule = rule_line(self.width);
                self.rendered.push(&rule, "dim");
                self.push_blank_line();
            }
            // 块级 HTML（`<div>`、`<br>` 之类）自成一块；行内 HTML 只当弱化文本。
            Event::Html(text) => {
                self.push_newline();
                self.push_text(text.trim_end(), "dim");
                self.push_newline();
            }
            Event::InlineHtml(text) => {
                self.flush_soft_break(text.chars().next());
                self.push_text(&text, "dim");
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.push_newline(),
            Tag::Heading { level, .. } => {
                self.push_newline();
                self.modifiers.extend(heading_style(level));
            }
            Tag::CodeBlock(kind) => {
                self.push_newline();
                // 列表项里直接放代码块时没有正文事件来消费行首前缀，先把它铺出去。
                if let Some(prefix) = self.pending_prefix.take() {
                    let style = self.style();
                    self.rendered.push(&prefix, &style);
                }
                self.in_code_block = true;
                self.code_language = fence_language(&kind);
                self.code_scan = ScanState::default();
            }
            Tag::List(start) => {
                self.push_newline();
                self.lists.push(start);
                self.counters.push(start.unwrap_or(1));
            }
            Tag::Item => {
                self.push_newline();
                let indent = LIST_INDENT.repeat(self.lists.len().saturating_sub(1));
                let prefix = match self.lists.last() {
                    Some(Some(_)) => {
                        let number = self.counters.last().copied().unwrap_or(1);
                        if let Some(counter) = self.counters.last_mut() {
                            *counter = number + 1;
                        }
                        format!("{indent}{number}. ")
                    }
                    _ => format!("{indent}{BULLET}"),
                };
                self.pending_prefix = Some(prefix);
            }
            Tag::BlockQuote(_) => {
                self.push_newline();
                self.quote_depth += 1;
            }
            Tag::Table(aligns) => {
                self.push_newline();
                self.table = Some(TableState {
                    aligns,
                    ..TableState::default()
                });
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.in_header = true;
                }
            }
            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.cell = Some(StyledText::new());
                }
            }
            Tag::Emphasis => self.modifiers.push("italic"),
            Tag::Strong => self.modifiers.push("bold"),
            Tag::Strikethrough => self.modifiers.push("strike"),
            Tag::Link { dest_url, .. } => {
                self.link_depth += 1;
                self.link_urls.push(dest_url.to_string());
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.push_blank_line(),
            TagEnd::Heading(_) => {
                self.push_newline();
                self.push_blank_line();
                self.modifiers.pop();
            }
            TagEnd::CodeBlock => {
                self.push_newline();
                self.push_blank_line();
                self.in_code_block = false;
            }
            TagEnd::Item => self.push_newline(),
            TagEnd::List(_) => {
                self.lists.pop();
                self.counters.pop();
                if self.lists.is_empty() {
                    self.push_blank_line();
                }
            }
            TagEnd::BlockQuote(_) => {
                self.push_newline();
                self.push_blank_line();
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    let block = render_table(&table, self.width);
                    self.rendered.append_text(&block);
                    self.at_line_start = false;
                    self.push_newline();
                    self.push_blank_line();
                }
            }
            TagEnd::TableHead => {
                // 表头行本身就是 `TableHead` 节点（pulldown-cmark 把解析出的表格行直接改名为
                // `TableHead`，不再额外发 `TableRow`），因此在这里收行并记下表头行数。
                if let Some(table) = self.table.as_mut() {
                    if !table.row.is_empty() {
                        let row = std::mem::take(&mut table.row);
                        table.rows.push(row);
                    }
                    table.header_rows = table.rows.len();
                    table.in_header = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    if !table.row.is_empty() {
                        let row = std::mem::take(&mut table.row);
                        table.rows.push(row);
                    }
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    if let Some(cell) = table.cell.take() {
                        table.row.push(cell);
                    }
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.modifiers.pop();
            }
            TagEnd::Link => {
                self.link_depth = self.link_depth.saturating_sub(1);
                self.link_urls.pop();
            }
            _ => {}
        }
    }
}

/// 围栏信息串 → 语言名：只看首个词元（```rust,ignore / ```sh 都取第一段）。
fn fence_language(kind: &CodeBlockKind<'_>) -> String {
    match kind {
        CodeBlockKind::Fenced(info) => info
            .split(|ch: char| ch.is_whitespace() || ch == ',')
            .next()
            .unwrap_or("")
            .trim()
            .to_string(),
        CodeBlockKind::Indented => String::new(),
    }
}

/// 表格：按内容定列宽，知道窗口宽度时先收紧最长列，超宽单元格折行显示。
///
/// 有空间时画完整单线框（每格左右各留 [`TABLE_PADDING`] 列空白），框线与内边距都计入
/// 宽度预算，不把短列或小表硬拉满窗口。窄屏先去掉内边距，再放不下最小列宽与框线时
/// 退化成逐格折行的纯文本（不丢内容）。框线用弱化色，单元格保留自己的样式。
fn render_table(table: &TableState, width: usize) -> StyledText {
    let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut rendered = StyledText::new();
    if columns == 0 {
        return rendered;
    }
    let mut widths = vec![1usize; columns];
    for row in &table.rows {
        for (column, cell) in widths.iter_mut().zip(row) {
            *column = (*column).max(cell.display_width());
        }
    }
    let budget = width.saturating_sub(columns + 1);
    let minimum: usize = widths.iter().map(|&w| w.min(TABLE_MIN_COLUMN)).sum();
    if budget < minimum {
        return render_table_fallback(table, width);
    }
    let padding = if budget >= minimum + 2 * columns * TABLE_PADDING {
        TABLE_PADDING
    } else {
        0
    };
    shrink_columns(&mut widths, budget - 2 * columns * padding, TABLE_MIN_COLUMN);
    rendered.push(&border_line(&widths, padding, TABLE_TOP), "dim");
    let pad = " ".repeat(padding);
    for (row_index, row) in table.rows.iter().enumerate() {
        rendered.push("\n", "");
        // 每个单元格先各自折成若干行，再按本行最高的一格逐行拼接：
        // 这样短单元格与长单元格在同一物理行上仍然对齐。
        let cells: Vec<Vec<StyledText>> = widths
            .iter()
            .enumerate()
            .map(|(index, column)| {
                cell_lines(
                    row.get(index),
                    *column,
                    table.aligns.get(index).copied(),
                )
            })
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
        for line_index in 0..height {
            if line_index > 0 {
                rendered.push("\n", "");
            }
            for (index, column_lines) in cells.iter().enumerate() {
                rendered.push(TABLE_BAR, "dim");
                rendered.push(&pad, "");
                match column_lines.get(line_index) {
                    Some(line) => rendered.append_text(line),
                    None => rendered.push(&" ".repeat(widths[index]), ""),
                }
                rendered.push(&pad, "");
            }
            rendered.push(TABLE_BAR, "dim");
        }
        if row_index + 1 == table.header_rows && row_index + 1 < table.rows.len() {
            rendered.push("\n", "");
            rendered.push(&border_line(&widths, padding, TABLE_MIDDLE), "dim");
        }
    }
    rendered.push("\n", "");
    rendered.push(&border_line(&widths, padding, TABLE_BOTTOM), "dim");
    rendered
}

/// 框线行：`[左端, 列间接头, 右端]` 配每列宽（加两侧内边距）铺横线。
fn border_line(widths: &[usize], padding: usize, [left, joint, right]: [char; 3]) -> String {
    let mut line = String::new();
    line.push(left);
    for (index, width) in widths.iter().enumerate() {
        if index > 0 {
            line.push(joint);
        }
        line.extend(std::iter::repeat_n(RULE_GLYPH, width + 2 * padding));
    }
    line.push(right);
    line
}

fn render_table_fallback(table: &TableState, width: usize) -> StyledText {
    let mut rendered = StyledText::new();
    for cell in table.rows.iter().flatten() {
        for source in cell.split_lines() {
            for line in wrap_styled(&source, width.max(1)) {
                if !rendered.is_empty() {
                    rendered.push("\n", "");
                }
                rendered.append_text(&line);
            }
        }
    }
    rendered
}

/// 先保留能放下的短列，再将剩余预算均分给长列。
fn shrink_columns(widths: &mut [usize], budget: usize, min_width: usize) {
    if widths.iter().sum::<usize>() <= budget {
        return;
    }
    let mut order: Vec<usize> = (0..widths.len()).collect();
    order.sort_unstable_by_key(|&index| widths[index]);
    let mut fixed = 0usize;
    for (position, &index) in order.iter().enumerate() {
        let remaining = order.len() - position;
        let available = budget.saturating_sub(fixed);
        let cap = available / remaining;
        if widths[index] <= cap {
            fixed += widths[index];
            continue;
        }
        let extra = available % remaining;
        for (offset, &capped) in order[position..].iter().enumerate() {
            widths[capped] = (cap + usize::from(offset < extra)).max(min_width);
        }
        return;
    }
}

/// 一个单元格按列宽折成若干行，每行都已补齐到整列宽。
///
/// 超宽内容换行而不是截断——表格里的长文本（URL、路径、句子）被 `…` 吃掉就等于没显示。
fn cell_lines(
    cell: Option<&StyledText>,
    column: usize,
    align: Option<Alignment>,
) -> Vec<StyledText> {
    let Some(cell) = cell else {
        return vec![StyledText::styled(&" ".repeat(column), "")];
    };
    let mut lines: Vec<StyledText> = Vec::new();
    for source in cell.split_lines() {
        let wrapped = wrap_styled(&source, column);
        if wrapped.is_empty() {
            lines.push(StyledText::styled(&" ".repeat(column), ""));
        } else {
            for line in wrapped {
                lines.push(align_line(&line, column, align));
            }
        }
    }
    if lines.is_empty() {
        lines.push(StyledText::styled(&" ".repeat(column), ""));
    }
    lines
}

/// 把一行 `StyledText` 按显示宽度折成多行，保留每段的样式。
///
/// 优先在空白处断行（英文按词折，不至于把单词劈成两半）；找不到空白就硬断，
/// 长 URL、长路径这类没有空白的串照此处理。宽度为 0 时直接返回空。
fn wrap_styled(cell: &StyledText, width: usize) -> Vec<StyledText> {
    if width == 0 {
        return Vec::new();
    }
    if cell.display_width() <= width {
        return vec![cell.clone()];
    }
    // 先摊平成 `(字符, 样式, 链接)`：断行要同时切字符和样式，用字符流算最省心。
    let mut chars: Vec<(char, String, Option<String>)> = Vec::new();
    for span in cell.spans() {
        let style = if span.style.is_empty() {
            cell.base_style().to_string()
        } else {
            span.style.clone()
        };
        for ch in span.text.chars() {
            chars.push((ch, style.clone(), span.link.clone()));
        }
    }

    let mut lines: Vec<StyledText> = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        // 段首的空换行直接吃掉：它对应的就是一个空行，交给外层按空行处理。
        if chars[start].0 == '\n' {
            start += 1;
            continue;
        }
        let mut end = start;
        let mut used = 0usize;
        let mut break_after = None;
        let mut overflow = false;
        while end < chars.len() {
            let (ch, _, _) = &chars[end];
            if *ch == '\n' {
                break;
            }
            let cells = char_width(*ch);
            if used + cells > width {
                overflow = true;
                break;
            }
            used += cells;
            end += 1;
            if ch.is_whitespace()
                || (cells == 2
                    && !"（《「『【“‘".contains(*ch)
                    && !chars
                        .get(end)
                        .is_some_and(|(next, _, _)| "，。！？、：；）》」』】”’".contains(*next)))
            {
                break_after = Some(end);
            }
        }
        // 极窄列里连一个字符都放不下时硬吃一个，否则会原地打转。
        if end == start {
            end = start + 1;
        }
        let cut = if overflow { break_after.unwrap_or(end) } else { end };
        let mut piece = StyledText::new();
        // 把样式与链接都相同的相邻字符并回一段，避免按字符拆分后在长文本里产生海量碎片 span。
        let mut run = String::new();
        let mut run_style = "";
        let mut run_link: Option<&str> = None;
        let mut has_run = false;
        for (ch, style, link) in &chars[start..cut] {
            let link = link.as_deref();
            if has_run && run_style == style.as_str() && run_link == link {
                run.push(*ch);
                continue;
            }
            if has_run {
                piece.push_link(&run, run_style, run_link);
                run.clear();
            }
            run.push(*ch);
            run_style = style.as_str();
            run_link = link;
            has_run = true;
        }
        if has_run {
            piece.push_link(&run, run_style, run_link);
        }
        lines.push(piece);
        start = cut;
    }
    lines
}

/// 按对齐方式把一行补到整列宽。
fn align_line(line: &StyledText, column: usize, align: Option<Alignment>) -> StyledText {
    let used = line.display_width();
    let pad = column.saturating_sub(used);
    let (left, right) = match align {
        Some(Alignment::Right) => (pad, 0),
        Some(Alignment::Center) => (pad / 2, pad - pad / 2),
        _ => (0, pad),
    };
    let mut out = StyledText::new();
    if left > 0 {
        out.push(&" ".repeat(left), "");
    }
    out.append_text(line);
    if right > 0 {
        out.push(&" ".repeat(right), "");
    }
    out
}

/// 对映 `_UniformGrayMarkdown`：保留 Markdown 结构，把全部前景统一为思考区灰阶。
pub fn uniform_gray(markdown: &str) -> StyledText {
    uniform_gray_with_width(markdown, usize::MAX)
}

/// 同上，但知道可用列宽（分隔线与表格按它排版）。
pub fn uniform_gray_with_width(markdown: &str, width: usize) -> StyledText {
    let body = render_markdown_with_width(markdown, width);
    let mut rendered = StyledText::new();
    for span in body.spans() {
        if span.text.is_empty() {
            continue;
        }
        let style = if span.style.is_empty() {
            "bright_black".to_string()
        } else {
            format!("{} bright_black", span.style)
        };
        rendered.push_link(&span.text, &style, span.link.as_deref());
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 表格输出的非空物理行（末尾换行切出的空行不算表格行）。
    fn table_lines(text: &StyledText) -> Vec<String> {
        text.plain()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect()
    }

    fn table_widest(text: &StyledText) -> usize {
        text.plain().lines().map(text_width).max().unwrap_or(0)
    }

    /// 去掉空白与框线后剩下的单元格文本，用来校验内容一个字符都没丢。
    fn table_content(text: &StyledText) -> String {
        const FRAME: &str = "┌─┬┐├┼┤└┴┘│";
        text.plain()
            .chars()
            .filter(|ch| !ch.is_whitespace() && !FRAME.contains(*ch))
            .collect()
    }

    /// 一行里所有竖线的显示列位置（按显示宽度算，中文不能按字节偏移）。
    fn bar_positions(line: &str) -> Vec<usize> {
        let mut column = 0usize;
        let mut positions = Vec::new();
        for ch in line.chars() {
            if ch == '│' {
                positions.push(column);
            }
            column += char_width(ch);
        }
        positions
    }

    #[test]
    fn plain_paragraph_becomes_one_line() {
        let rendered = render_markdown("你好，世界");
        assert_eq!(rendered.plain().trim_end(), "你好，世界");
    }

    #[test]
    fn heading_is_bold_with_blank_line() {
        let rendered = render_markdown("# 标题");
        assert_eq!(rendered.plain(), "标题\n\n");
        assert!(rendered.spans()[0].style.contains("bold"));
    }

    #[test]
    fn heading_levels_are_distinguishable() {
        // H1 黄、H2 青、H3 及以下白，三者都加粗：层级靠色相区分，不靠下划线或压暗。
        let cases = [("# 一", "yellow"), ("## 二", "cyan"), ("### 三", "white")];
        for (source, color) in cases {
            let style = render_markdown(source).spans()[0].style.clone();
            assert!(style.contains("bold"), "{source} 应当加粗，实际 {style}");
            assert!(
                style.contains(color),
                "{source} 应当是 {color}，实际 {style}"
            );
            assert!(
                !style.contains("dim"),
                "{source} 不该再压暗，实际 {style}"
            );
        }
    }

    #[test]
    fn deeper_headings_stay_white() {
        for source in ["#### 四", "##### 五", "###### 六"] {
            let style = render_markdown(source).spans()[0].style.clone();
            assert!(style.contains("bold") && style.contains("white"), "{source} → {style}");
        }
    }

    #[test]
    fn no_heading_is_underlined() {
        // 下划线原来是 H1 的层级标记，现在层级改由颜色表达，标题一律不带它。
        for source in ["# 一", "## 二", "### 三"] {
            let style = render_markdown(source).spans()[0].style.clone();
            assert!(!style.contains("underline"), "{source} → {style}");
        }
    }

    #[test]
    fn strong_and_emphasis_carry_modifiers() {
        let rendered = render_markdown("普通 **粗** 与 *斜* 结束");
        assert_eq!(rendered.plain().trim_end(), "普通 粗 与 斜 结束");
        let styles: Vec<&str> = rendered
            .spans()
            .iter()
            .map(|span| span.style.as_str())
            .collect();
        assert!(styles.contains(&"bold"));
        assert!(styles.contains(&"italic"));
    }

    #[test]
    fn inline_code_uses_code_background() {
        let rendered = render_markdown("调用 `worklog` 工具");
        assert!(rendered.plain().contains("worklog"));
        assert!(rendered
            .spans()
            .iter()
            .any(|span| span.style == inline_code_style()));
    }

    #[test]
    fn fenced_code_block_keeps_lines_with_background() {
        let rendered = render_markdown("```rust\nlet a = 1;\nlet b = 2;\n```");
        let plain = rendered.plain();
        assert!(plain.contains("let a = 1;"));
        assert!(plain.contains("let b = 2;"));
        assert!(rendered
            .spans()
            .iter()
            .any(|span| span.style == code_block_style()));
    }

    #[test]
    fn fenced_code_block_highlights_tokens_by_language() {
        let rendered = render_markdown("```rust\nlet a = 1; // 注释\n```");
        let styles: Vec<&str> = rendered
            .spans()
            .iter()
            .map(|span| span.style.as_str())
            .collect();
        assert!(
            styles.iter().any(|style| style.contains("#66d9ef")),
            "关键字应当着色"
        );
        assert!(
            styles.iter().any(|style| style.contains("#ae81ff")),
            "数字应当着色"
        );
        assert!(
            styles.iter().any(|style| style.contains("#75715e")),
            "注释应当着色"
        );
    }

    #[test]
    fn unknown_fence_language_keeps_the_plain_code_style() {
        let rendered = render_markdown("```\nlet a = 1;\n```");
        let code = rendered
            .spans()
            .iter()
            .find(|span| span.text.contains("let a = 1;"))
            .expect("代码行应当被渲染");
        assert_eq!(
            code.style,
            code_block_style(),
            "无语言信息时不应逐 token 着色"
        );
    }

    #[test]
    fn python_fence_keeps_triple_quote_state_across_lines() {
        let rendered = render_markdown("```python\ntext = \"\"\"第一行\n第二行\"\"\"\n```");
        let second = rendered
            .spans()
            .iter()
            .find(|span| span.text.contains("第二行"))
            .expect("第二行应当被渲染");
        assert!(
            second.style.contains("#e6db74"),
            "三引号状态应当跨行保留，第二行整行是字符串色"
        );
    }

    #[test]
    fn bullet_and_ordered_lists_get_prefixes() {
        let bullet = render_markdown("- 第一项\n- 第二项");
        assert!(bullet.plain().contains("• 第一项"));
        assert!(bullet.plain().contains("• 第二项"));

        let ordered = render_markdown("1. 甲\n2. 乙");
        assert!(ordered.plain().contains("1. 甲"));
        assert!(ordered.plain().contains("2. 乙"));
    }

    #[test]
    fn nested_list_indents_by_depth() {
        let rendered = render_markdown("- 外层\n  - 内层");
        assert!(rendered.plain().contains("• 外层"));
        assert!(rendered.plain().contains("  • 内层"));
    }

    #[test]
    fn task_list_markers_use_checkbox_glyphs() {
        let rendered = render_markdown("- [x] 完成项\n- [ ] 未完成项");
        let plain = rendered.plain();
        assert!(plain.contains("☑ 完成项"));
        assert!(plain.contains("☐ 未完成项"));
    }

    #[test]
    fn soft_break_between_cjk_keeps_no_extra_space() {
        // 中文排版里「甲\n乙」不该被拼成「甲 乙」：多出来的词距在窄屏上很显眼。
        let soft = render_markdown("第一行\n第二行");
        assert_eq!(soft.plain().trim_end(), "第一行第二行");
        // 英文仍保留可折叠空白。
        let latin = render_markdown("first\nsecond");
        assert_eq!(latin.plain().trim_end(), "first second");
        // 中英混排保留英文那一侧的空格。
        let mixed = render_markdown("中文\nlatin");
        assert_eq!(mixed.plain().trim_end(), "中文 latin");
        let hard = render_markdown("第一行  \n第二行");
        assert_eq!(hard.plain().trim_end(), "第一行\n第二行");
    }

    #[test]
    fn links_are_underlined_and_blue() {
        let rendered = render_markdown("见 [文档](https://example.com)");
        assert!(rendered.plain().contains("文档"));
        let span = rendered
            .spans()
            .iter()
            .find(|span| span.text.contains("文档"))
            .expect("链接文字应有对应分段");
        assert!(span.style.contains("underline") && span.style.contains("blue"));
        assert_eq!(span.link.as_deref(), Some("https://example.com"));
    }

    #[test]
    fn link_targets_survive_emphasis_and_line_splitting() {
        let rendered = render_markdown("看 **[文档](https://example.com)** 完");
        let link = rendered
            .spans()
            .iter()
            .find(|span| span.text.contains("文档"))
            .expect("链接文字应有对应分段");
        assert_eq!(link.link.as_deref(), Some("https://example.com"));
        assert!(link.style.contains("bold"), "{link:?}");
        let plain = rendered
            .spans()
            .iter()
            .find(|span| span.text == "看 ")
            .expect("链接前的普通文字");
        assert_eq!(plain.link, None);

        let split = render_markdown("[一行](https://example.com/a)");
        let lines = split.split_lines();
        let link_line = lines
            .iter()
            .flat_map(|line| line.spans())
            .find(|span| span.text.contains("一行"))
            .expect("拆分后链接文字仍在");
        assert_eq!(link_line.link.as_deref(), Some("https://example.com/a"));
    }

    #[test]
    fn rule_renders_a_horizontal_line() {
        let rendered = render_markdown("上面\n\n---\n\n下面");
        assert!(rendered.plain().contains(&RULE_GLYPH.to_string().repeat(RULE_WIDTH)));
        assert!(rendered.plain().contains("上面"));
        assert!(rendered.plain().contains("下面"));
    }

    #[test]
    fn rule_fills_the_available_width() {
        // 分隔线要跟着窗口走，固定 16 列在宽窗口里看着像断了一截。
        let narrow = render_markdown_with_width("---", 20);
        let wide = render_markdown_with_width("---", 60);
        let line_of = |text: &StyledText| {
            text.plain()
                .lines()
                .find(|line| line.starts_with(RULE_GLYPH))
                .map(|line| line.chars().count())
                .unwrap_or(0)
        };
        assert_eq!(line_of(&narrow), 20);
        assert_eq!(line_of(&wide), 60);
        // 极窄时不低于下限，极宽时封顶。
        assert_eq!(line_of(&render_markdown_with_width("---", 3)), RULE_MIN_WIDTH);
        assert_eq!(
            line_of(&render_markdown_with_width("---", 9999)),
            RULE_MAX_WIDTH
        );
    }

    #[test]
    fn blockquote_lines_carry_prefix() {
        let rendered = render_markdown("> 引用内容");
        assert!(rendered.plain().contains("│ 引用内容"));
    }

    #[test]
    fn blockquote_second_paragraph_keeps_the_bar() {
        // 引用里换段的第二个段落也要带竖线，否则看起来像引用已经结束。
        let rendered = render_markdown("> 第一段\n>\n> 第二段");
        let plain = rendered.plain();
        assert!(plain.contains("│ 第一段"), "{plain:?}");
        assert!(plain.contains("│ 第二段"), "{plain:?}");
    }

    #[test]
    fn table_uses_complete_box_frame_with_padding() {
        let rendered = render_markdown("| 名称 | 值 |\n| --- | --- |\n| a | 1 |\n| bb | 22 |");
        let lines = table_lines(&rendered);
        assert_eq!(
            lines,
            vec![
                "┌──────┬────┐",
                "│ 名称 │ 值 │",
                "├──────┼────┤",
                "│ a    │ 1  │",
                "│ bb   │ 22 │",
                "└──────┴────┘",
            ],
            "完整单线框、每格两侧各 1 空格、正文行之间无横线"
        );
        // 所有物理行（含框线行）显示宽度一致，且等于自然内容宽 + 内边距 + 框线。
        let widths: Vec<usize> = lines.iter().map(|line| text_width(line)).collect();
        assert!(widths.iter().all(|width| *width == 13), "各行等宽：{widths:?}");
        // 框线用弱化色，不抢正文。
        let border = rendered
            .spans()
            .iter()
            .find(|span| span.text.contains('┌'))
            .expect("上框线应被渲染");
        assert!(border.style.contains("dim"), "框线应为弱化色：{border:?}");
        let bar = rendered
            .spans()
            .iter()
            .find(|span| span.text == TABLE_BAR)
            .expect("竖线应被渲染");
        assert!(bar.style.contains("dim"), "竖线应为弱化色：{bar:?}");
    }

    #[test]
    fn table_header_is_bold_and_body_is_not() {
        let rendered = render_markdown("| h |\n| --- |\n| b |");
        let header = rendered
            .spans()
            .iter()
            .find(|span| span.text.contains('h'))
            .expect("表头应被渲染");
        assert!(header.style.contains("bold"), "表头要加粗：{header:?}");
        let body = rendered
            .spans()
            .iter()
            .find(|span| span.text.contains('b'))
            .expect("数据行应被渲染");
        assert!(!body.style.contains("bold"), "数据行不加粗：{body:?}");
    }

    #[test]
    fn table_shrinks_to_the_window_and_wraps_wide_cells() {
        let markdown = "| 项目 | 说明 |\n| --- | --- |\n| 甲 | 一段非常长的说明文字 |";
        let wide = render_markdown_with_width(markdown, 80);
        let narrow = render_markdown_with_width(markdown, 24);
        assert!(table_widest(&wide) <= 80);
        assert!(table_widest(&narrow) <= 24, "窄窗口下表格要收进来");
        // 内容超出列宽要换行，而不是拿 `…` 省略掉。
        let plain = narrow.plain();
        assert!(
            !plain.contains('…'),
            "不该再出现省略号：{plain:?}"
        );
        assert!(
            plain.contains("非常长的"),
            "被折开的内容要完整保留：{plain:?}"
        );
        // 宽窗口下不该被折行：整句在同一行里。
        assert!(
            wide.plain().contains("一段非常长的说明文字"),
            "宽窗口不折行：{:?}",
            wide.plain()
        );
        // 收进来之后各行列数必须一致，否则列关系就断了（末尾换行切出的空行不算表格行）。
        let widths: Vec<usize> = plain
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(text_width)
            .collect();
        assert!(
            widths.windows(2).all(|pair| pair[0] == pair[1]),
            "各行应等宽：{widths:?}"
        );
    }

    #[test]
    fn a_long_url_wraps_without_being_truncated() {
        // 没有空白的串只能硬断，但一个字符都不能少。
        let url = "https://example.com/very/long/path/that/never/ends/anywhere.html";
        let markdown = format!("| 链接 |\n| --- |\n| {url} |");
        let rendered = render_markdown_with_width(&markdown, 20);
        let plain = rendered.plain();
        assert!(!plain.contains('…'), "不该省略：{plain:?}");
        let joined: String = plain.chars().filter(|ch| !ch.is_whitespace() && *ch != '│').collect();
        assert!(
            joined.contains(url),
            "URL 要完整保留（允许被折行切开）：{plain:?}"
        );
    }

    #[test]
    fn english_wraps_at_spaces_not_mid_word() {
        // 有空白的英文按词折，不该把单词劈成两半。
        let markdown = "| 说明 |\n| --- |\n| alpha beta gamma delta |";
        let rendered = render_markdown_with_width(markdown, 16);
        let plain = rendered.plain();
        assert!(!plain.contains('…'), "不该省略：{plain:?}");
        for word in ["alpha", "beta", "gamma", "delta"] {
            assert!(plain.contains(word), "单词 {word} 不该被拆开：{plain:?}");
        }
        // 尾行放得下剩余内容时不能回退到前面的空格再断一次。
        assert!(
            plain.lines().any(|line| line.contains("gamma delta")),
            "尾行应把 gamma delta 留在同一行：{plain:?}"
        );
    }

    #[test]
    fn wrap_styled_keeps_fitting_tail_on_one_line() {
        let cell = StyledText::styled("aa bb cc dd", "");
        let lines: Vec<String> = wrap_styled(&cell, 8)
            .iter()
            .map(StyledText::plain)
            .collect();
        assert_eq!(lines, vec!["aa bb ", "cc dd"], "尾行能放下时不该回退断词");
    }

    #[test]
    fn wrapped_cells_keep_rows_in_column() {
        // 一格折成两行时，同一行的其他格要跟着占两行，竖线才对得齐。
        let markdown = "| 名 | 说明 |\n| --- | --- |\n| 甲 | 一二三四五六七八九十 |\n| 乙 | 短 |";
        let rows = table_lines(&render_markdown_with_width(markdown, 20));
        assert_eq!(rows.len(), 7, "{rows:?}");
        assert!(rows.iter().all(|row| text_width(row) == 20));
        assert_eq!(bar_positions(&rows[4]), bar_positions(&rows[3]));
        assert!(rows[4].contains("六七八九十"));
    }

    #[test]
    fn table_columns_are_padded_to_equal_width() {
        // 同列内容长短不同也要补齐成同一列宽，否则竖线会歪。
        let rendered = render_markdown("| a | b |\n| --- | --- |\n| 甲 | 1 |\n| 乙乙 | 22 |");
        let rows = table_lines(&rendered);
        assert!(rows.len() >= 6, "{rows:?}");
        // 竖线所在列按**显示列**算，不能按字节偏移（中文是多字节）。
        let expected = bar_positions(&rows[1]);
        assert_eq!(expected, vec![0, 7, 12], "自然列宽应为 4 与 2：{rows:?}");
        let content_rows: Vec<&String> = rows.iter().filter(|row| row.contains('│')).collect();
        assert_eq!(content_rows.len(), 3, "表头加两行数据：{rows:?}");
        for row in content_rows {
            assert_eq!(bar_positions(row), expected, "竖线应逐行对齐：{rows:?}");
        }
        // 各行显示宽度也必须一致（补齐到整列再加框线与内边距）。
        let widths: Vec<usize> = rows.iter().map(|row| text_width(row)).collect();
        assert!(
            widths.windows(2).all(|pair| pair[0] == pair[1]),
            "各行应等宽：{rows:?} -> {widths:?}"
        );
    }

    #[test]
    fn table_respects_column_alignment() {
        // 左对齐列的补白在右、右对齐列的补白在左：同一行里能看出两列朝向不同。
        let rendered = render_markdown("| h1 | h2 |\n| :-- | --: |\n| a | b |");
        let lines = table_lines(&rendered);
        assert_eq!(lines[1], "│ h1 │ h2 │");
        assert_eq!(
            lines[3], "│ a  │  b │",
            "左对齐贴左、右对齐贴右：{:?}",
            rendered.plain()
        );
    }

    #[test]
    fn chinese_table_keeps_short_first_column_and_wraps_long_cells() {
        let long = "手工纺纱是主要有偿职业。".repeat(10);
        let markdown = format!(
            "| 维度 | 变化 |\n| --- | --- |\n| 被替代的群体 | {long} |\n| 替代规模（棉纺） | 约 37,000 |"
        );
        for width in [40, 60, 100, 144] {
            let rendered = render_markdown_with_width(&markdown, width);
            let rows = table_lines(&rendered);
            assert!(rows.iter().all(|row| text_width(row) == width));
            for row in rows.iter().filter(|row| row.starts_with('│')) {
                assert_eq!(bar_positions(row), [0, 19, width - 1], "{row}");
            }
            assert_eq!(
                table_content(&rendered),
                format!("维度变化被替代的群体{long}替代规模（棉纺）约37,000")
            );
        }
    }

    #[test]
    fn mixed_text_wraps_between_chinese_characters() {
        let cell = StyledText::styled("15% 的妇女与儿童，靠纺纱为业。", "");
        let lines = wrap_styled(&cell, 16);
        assert_eq!(lines[0].plain(), "15% 的妇女与儿");
        assert_eq!(lines[1].plain(), "童，靠纺纱为业。");
    }

    #[test]
    fn small_table_keeps_natural_width_without_stretching() {
        let rendered =
            render_markdown_with_width("| a | b |\n| --- | --- |\n| 1 | 2 |", 100);
        let lines = table_lines(&rendered);
        let width = text_width(&lines[0]);
        assert_eq!(width, 9, "内容 2 + 竖线 3 + 内边距 4：{lines:?}");
        assert!(width < 100, "小表不该被硬拉满窗口：{lines:?}");
        assert!(lines.iter().all(|line| text_width(line) == width), "{lines:?}");
    }

    #[test]
    fn narrow_table_drops_padding_before_falling_back() {
        let markdown = "| 甲 | 乙 |\n| --- | --- |\n| a | b |";
        // 11 格刚好放得下内边距，保留每格两侧 1 空格。
        let padded = render_markdown_with_width(markdown, 11);
        let padded_lines = table_lines(&padded);
        assert_eq!(padded_lines[1], "│ 甲 │ 乙 │");
        assert!(padded_lines.iter().all(|line| text_width(line) == 11));

        // 10 格放不下带内边距的最小表：先去内边距，仍不拉伸到窗口宽。
        let bare = render_markdown_with_width(markdown, 10);
        let bare_lines = table_lines(&bare);
        assert_eq!(bare_lines[1], "│甲│乙│", "窄屏先去内边距：{bare_lines:?}");
        assert_eq!(bare_lines[3], "│a │b │", "{bare_lines:?}");
        assert!(
            bare_lines.iter().all(|line| text_width(line) == 7),
            "保留自然宽度：{bare_lines:?}"
        );
    }

    #[test]
    fn ultra_narrow_table_falls_back_to_plain_wrapped_lines() {
        let description = "一段很长的说明文字用来验证退化展示不会丢失任何内容";
        let markdown = format!(
            "| 维度 | 变化 |\n| --- | --- |\n| 被替代的群体 | {description} |"
        );
        let width = 6;
        let rendered = render_markdown_with_width(&markdown, width);
        let plain = rendered.plain();
        assert!(
            !plain.contains('┌') && !plain.contains('│') && !plain.contains('└'),
            "退化展示不再画框：{plain:?}"
        );
        assert!(!plain.contains('…'), "退化展示也不省略：{plain:?}");
        for line in plain.lines().filter(|line| !line.trim().is_empty()) {
            assert!(text_width(line) <= width, "每行不超过窗口：{line:?}");
        }
        let content: String = plain.chars().filter(|ch| !ch.is_whitespace()).collect();
        for expected in ["维度", "变化", "被替代的群体", description] {
            assert!(content.contains(expected), "内容 {expected} 不能丢：{plain:?}");
        }
    }

    #[test]
    fn shrink_columns_caps_longest_columns_first() {
        let mut mixed = [5, 41, 39];
        shrink_columns(&mut mixed, 50, TABLE_MIN_COLUMN);
        assert_eq!(mixed, [5, 22, 23]);
        let mut floor = [1, 10, 10];
        shrink_columns(&mut floor, 5, TABLE_MIN_COLUMN);
        assert_eq!(floor, [1, 2, 2]);
    }

    #[test]
    fn wrapped_table_cells_keep_inline_styles() {
        let markdown = "| 说明 |\n| --- |\n| 前面 `worklog` 后面还有很长的说明文字 |";
        let rendered = render_markdown_with_width(markdown, 20);
        let code: String = rendered
            .spans()
            .iter()
            .filter(|span| span.style.contains("cyan"))
            .map(|span| span.text.as_str())
            .collect();
        assert_eq!(code, "worklog");
        assert!(table_content(&rendered).contains("后面还有很长的说明文字"));
    }

    #[test]
    fn bullet_lines_report_a_continuation_prefix() {
        // 折行后的续行要停在同一缩进列，圆点换成等宽空白、引用竖线照抄。
        assert_eq!(continuation_prefix("• 正文"), "  ");
        assert_eq!(continuation_prefix("12. 正文"), "    ");
        assert_eq!(continuation_prefix("│ • 正文"), "│   ");
        assert_eq!(continuation_prefix("普通正文"), "");
    }

    #[test]
    fn code_lines_are_not_mistaken_for_list_items() {
        // 代码内容常常以 `• ` 或 `1. ` 开头，它们是内容而不是列表标记。
        let listed = render_markdown("- 真列表项");
        let line = listed.split_lines()[0].clone();
        assert!(!is_code_line(&line), "列表项不是代码行");
        let code = render_markdown("```\n• bullet\n1. numbered\n```");
        let code_lines: Vec<StyledText> = code
            .split_lines()
            .into_iter()
            .filter(|line| !line.plain().trim().is_empty())
            .collect();
        assert!(
            code_lines.iter().all(is_code_line),
            "代码块每行都应识别为代码行：{code_lines:?}"
        );
        // 代码行的 `• `/`1. ` 是内容：调用方靠 is_code_line 跳过悬挂缩进，两者必须配合。
        let prefixes: Vec<String> = code_lines
            .iter()
            .filter(|line| !is_code_line(line))
            .map(|line| continuation_prefix(&line.plain()))
            .collect();
        assert!(
            prefixes.is_empty(),
            "代码行已被 is_code_line 排除，不应再算结构前缀：{prefixes:?}"
        );
        // 行内代码与代码块共用同一块灰底，但它是正文，不能算代码行（否则列表项会丢悬挂缩进）。
        let inline = render_markdown("`worklog` 后面还有正文");
        let inline_line = inline.split_lines()[0].clone();
        assert!(!is_code_line(&inline_line), "行内代码不是代码块行");
    }

    #[test]
    fn code_block_inside_a_list_item_keeps_its_bullet() {
        // 列表项里直接放代码块时没有正文事件消费行首前缀，圆点不能被吞掉。
        let rendered = render_markdown("- 说明：\n\n  ```rust\n  let a = 1;\n  ```");
        let plain = rendered.plain();
        assert!(plain.contains("• 说明"), "{plain:?}");
        assert!(plain.contains("let a = 1;"), "{plain:?}");
    }

    #[test]
    fn uniform_gray_overrides_foreground_but_keeps_structure() {
        let rendered = uniform_gray("# 标题\n\n正文");
        assert!(rendered.plain().contains("标题"));
        assert!(rendered.plain().contains("正文"));
        assert!(rendered
            .spans()
            .iter()
            .all(|span| span.style.contains("bright_black")));
        // 结构样式（粗体）保留，只是叠加灰阶前景。
        assert!(rendered
            .spans()
            .iter()
            .any(|span| span.style.contains("bold")));
    }

    #[test]
    fn empty_markdown_renders_nothing() {
        assert_eq!(render_markdown("").plain(), "");
        assert_eq!(uniform_gray("").plain(), "");
    }
}
