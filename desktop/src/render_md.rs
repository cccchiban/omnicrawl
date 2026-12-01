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
                ui.text(body).selectable();
            }
            Md::Bullets(items) => {
                for (indent, body) in items {
                    let pad = "  ".repeat(indent.min(4));
                    ui.text(format_args!("{pad}• {body}")).selectable();
                }
            }
            Md::Ordered(items) => {
                for (number, body) in items {
                    ui.text(format_args!("{number}. {body}")).selectable();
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
        }
    }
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
