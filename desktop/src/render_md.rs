//! Markdown 渲染：把解析结果摊成 cpui 组件。
//!
//! cpui 的文本只有一种样式，所以「富文本」靠的是结构：标题用字号，代码块用等宽 + 底色，
//! 引用用底纹，表格用对齐的空格。行内标记在 `markdown` 解析时已经剥掉了。

use cpui::{Style, Ui};

use crate::highlight;
use crate::markdown::{self, Md};

/// 代码块最多画多少行（超出的折成一行提示）。
const CODE_LIMIT: usize = 60;

/// 画一段 Markdown。
pub fn draw(ui: &mut Ui<'_>, text: &str) {
    let theme = ui.theme();
    for block in markdown::parse(text) {
        match block {
            Md::Heading(level, body) => {
                if level <= 2 {
                    ui.heading(body);
                } else {
                    ui.text(body).font_bold();
                }
            }
            Md::Para(body) => {
                inline(ui, body.as_str());
            }
            Md::Bullets(items) => {
                for (indent, body) in items {
                    let pad = "  ".repeat(indent.min(4));
                    ui.row().w_fill().gap(0).children(|ui| {
                        ui.text(format_args!("{pad}• ")).selectable();
                        inline(ui, body.as_str());
                    });
                }
            }
            Md::Ordered(items) => {
                for (number, body) in items {
                    ui.row().w_fill().gap(0).children(|ui| {
                        ui.text(format_args!("{number}. ")).selectable();
                        inline(ui, body.as_str());
                    });
                }
            }
            Md::Quote(body) => {
                ui.container(
                    Style::column()
                        .w_fill()
                        .p(8)
                        .bg(theme.muted)
                        .rounded(theme.radius_sm),
                )
                .children(|ui| {
                    ui.text(body).text_sm().muted().selectable();
                });
            }
            Md::Code { lang, lines } => {
                let shown = lines.len().min(CODE_LIMIT);
                ui.container(
                    Style::column()
                        .w_fill()
                        .p(10)
                        .gap(2)
                        .bg(theme.muted)
                        .rounded(theme.radius_sm),
                )
                .children(|ui| {
                    if !lang.is_empty() {
                        ui.text(lang.as_str()).text_sm().muted();
                    }
                    for line in lines.iter().take(shown) {
                        code_line(ui, line);
                    }
                    if lines.len() > shown {
                        ui.text(format_args!("… 还有 {} 行", lines.len() - shown))
                            .text_sm()
                            .muted();
                    }
                });
            }
            Md::Table { head, rows } => {
                // 列宽按每列最长的那格算（按字符数近似，中文宽度 2），再补齐空格对齐。
                let columns = head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
                let mut widths = vec![1usize; columns];
                for (index, cell) in head.iter().enumerate() {
                    widths[index] = widths[index].max(display_width(cell));
                }
                for row in &rows {
                    for (index, cell) in row.iter().enumerate() {
                        widths[index] = widths[index].max(display_width(cell));
                    }
                }
                let render = |cells: &[String]| {
                    let mut line = String::new();
                    for index in 0..columns {
                        let cell = cells.get(index).map(String::as_str).unwrap_or("");
                        line.push_str(cell);
                        let pad = widths[index].saturating_sub(display_width(cell));
                        if index + 1 < columns {
                            line.push_str(&" ".repeat(pad + 2));
                        }
                    }
                    line
                };
                ui.text(render(&head)).mono().text_sm().font_bold();
                ui.separator();
                for row in &rows {
                    ui.text(render(row)).mono().text_sm();
                }
            }
            Md::Rule => {
                ui.separator();
            }
            Md::Math(body) => {
                // 真的排出来：分式、根号、上下标都是自己画的位置，不再是等宽源码。
                // 只留一条左侧的细竖线当「这是公式」的记号，不套背景框。
                ui.row().w_fill().gap(10).children(|ui| {
                    ui.container(
                        Style::column().w(2.0).h_fill().bg(theme.accent.alpha(0.45)),
                    );
                    ui.container(Style::column().gap(4)).children(|ui| {
                        if crate::math::is_typesettable(body.as_str()) {
                            crate::math::block(ui, body.as_str());
                        } else {
                            // 认不出的写法（多行对齐、矩阵环境…）仍按源码贴出来，别丢内容。
                            for line in body.lines() {
                                ui.text(format_args!("  {line}"))
                                    .mono()
                                    .text_sm()
                                    .text_color(theme.accent);
                            }
                        }
                    });
                });
            }
        }
    }
}

/// 一行文字：把行内公式（`$...$`）拆出来单独着色，其余照旧。
///
/// cpui 没有富文本，所以只能按片段拼：公式用等宽 + 强调色，普通文字正常字号。
fn inline(ui: &mut Ui<'_>, text: &str) {
    let theme = ui.theme();
    let segments = split_inline_math(text);
    if segments.len() <= 1 {
        ui.text(text).selectable();
        return;
    }
    ui.row().w_fill().gap(0).children(|ui| {
        for (part, math) in segments {
            if math {
                ui.text(part).mono().text_sm().text_color(theme.accent);
            } else {
                ui.text(part).selectable();
            }
        }
    });
}

/// 按 `$` 切段：`(文本, 是否是公式)`。落单的 `$`（没有配对）不当公式，原样留在文本里。
fn split_inline_math(text: &str) -> Vec<(String, bool)> {
    if !text.contains('$') {
        return vec![(text.to_string(), false)];
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut buffer = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '$' && index + 1 < chars.len() && chars[index + 1] == '$' {
            // 行内不该出现 `$$`：当成普通美元符号，避免把整行吃掉。
            buffer.push_str("$$");
            index += 2;
            continue;
        }
        if chars[index] == '$' {
            // 找配对：找不到就把这个 `$` 当普通字符。
            match chars[index + 1..].iter().position(|ch| *ch == '$') {
                Some(offset) if offset > 0 => {
                    if !buffer.is_empty() {
                        out.push((std::mem::take(&mut buffer), false));
                    }
                    let body: String = chars[index + 1..index + 1 + offset].iter().collect();
                    out.push((body, true));
                    index = index + 1 + offset + 1;
                    continue;
                }
                _ => {}
            }
        }
        buffer.push(chars[index]);
        index += 1;
    }
    if !buffer.is_empty() {
        out.push((buffer, false));
    }
    out
}

/// 一行代码：按片段拼成同一行（cpui 没有富文本，只能多个短 text 首尾相接）。
fn code_line(ui: &mut Ui<'_>, line: &str) {
    let theme = ui.theme();
    if line.trim().is_empty() {
        // 空行也要占位，否则代码块会被压掉行距。
        ui.text(" ").mono().text_sm();
        return;
    }
    ui.row().w_fill().gap(0).children(|ui| {
        for (text, kind) in highlight::split(line) {
            ui.text(text)
                .mono()
                .text_sm()
                .text_color(highlight::color(kind, &theme));
        }
    });
}

/// 等宽对齐用的显示宽度：中日韩字符按 2 格算。
fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| {
            let code = ch as u32;
            let wide = (0x1100..=0x115f).contains(&code)
                || (0x2e80..=0xa4cf).contains(&code)
                || (0xac00..=0xd7a3).contains(&code)
                || (0xf900..=0xfaff).contains(&code)
                || (0xfe30..=0xfe6f).contains(&code)
                || (0xff00..=0xff60).contains(&code)
                || (0xffe0..=0xffe6).contains(&code);
            if wide {
                2
            } else {
                1
            }
        })
        .sum()
}
