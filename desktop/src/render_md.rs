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
///
/// 块与块之间靠「上内边距」分档：标题大、正文小、围栏块（代码/表格/引用/公式）中等。
/// 父容器只给了 6px 的 `gap`，标题与上一块的 6px 读起来是粘连的。
pub fn draw(ui: &mut Ui<'_>, text: &str) {
    for (index, block) in markdown::parse(text).into_iter().enumerate() {
        let pad = top_pad(index, &block);
        if pad <= 0.0 {
            block_ui(ui, block);
            continue;
        }
        ui.container(Style::column().w_fill().pt(pad))
            .children(|ui| block_ui(ui, block));
    }
}

/// 这一块离上一块要空多少。
fn top_pad(index: usize, block: &Md) -> f32 {
    if index == 0 {
        return 0.0;
    }
    match block {
        Md::Heading(level, _) if *level <= 2 => 12.0,
        Md::Heading(_, _) => 8.0,
        Md::Para(_) | Md::Bullets(_) | Md::Ordered(_) => 4.0,
        Md::Quote(_) | Md::Code { .. } | Md::Table { .. } | Md::Math(_) | Md::Rule => 8.0,
    }
}

/// 一个块的画法。
fn block_ui(ui: &mut Ui<'_>, block: Md) {
    let theme = ui.theme();
    match block {
        Md::Heading(level, body) => {
            // 三级以上用粗体正文字号：再套标题字号，一条回复里会有好几行一样大的黑体。
            match level {
                1 => {
                    ui.title(body);
                }
                2 => {
                    ui.heading(body);
                }
                _ => {
                    ui.text(body).font_bold();
                }
            }
        }
            Md::Para(body) => {
                inline(ui, body.as_str());
            }
            Md::Bullets(items) => {
                for (indent, task, body) in items {
                    let pad = "  ".repeat(indent.min(4));
                    // 任务项画成方框，不再把 `[x]` 原样留在句首。
                    let mark = match task {
                        Some(true) => "▣ ",
                        Some(false) => "▢ ",
                        None => "• ",
                    };
                    ui.row().w_fill().gap(0).children(|ui| {
                        ui.text(format_args!("{pad}{mark}")).selectable();
                        inline(ui, body.as_str());
                    });
                }
            }
            Md::Ordered(items) => {
                for (indent, number, body) in items {
                    let pad = "  ".repeat(indent.min(4));
                    ui.row().w_fill().gap(0).children(|ui| {
                        ui.text(format_args!("{pad}{number}. ")).selectable();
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
                            // 认不出的环境（坐标图、自定义宏…）仍按源码贴出来，别丢内容。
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

/// 一行文字：把行内公式（`$...$`）拆出来，二维的（分式/根号/上下标）真排一遍，
/// 其余的仍按等宽 + 强调色拼在同一行里。
///
/// cpui 没有富文本，行内混排只能「拆段 + 对齐基线」：文字段用上内边距往下压，
/// 公式段画在自己的小画布上，两边共用一个基线，看起来才是一行。
fn inline(ui: &mut Ui<'_>, text: &str) {
    let theme = ui.theme();
    let segments = split_inline_math(text);
    if segments.len() <= 1 {
        ui.text(text).selectable();
        return;
    }
    // 只有真值得排的公式才走画布；纯线性的 `$a+b$` 保持等宽着色。
    let typeset: Vec<bool> = segments
        .iter()
        .map(|(part, math)| *math && crate::math::is_typesettable(part) && crate::math::has_2d(part))
        .collect();
    if !typeset.iter().any(|flag| *flag) {
        ui.row().w_fill().gap(0).children(|ui| {
            for (part, math) in segments {
                if math {
                    ui.text(part).mono().text_sm().text_color(theme.accent);
                } else {
                    ui.text(part).selectable();
                }
            }
        });
        return;
    }
    // 先量一遍：取「文字基线」与所有公式里较高的一侧，定出这一行共用的基线。
    let mut ascent = TEXT_BASELINE;
    let mut descent = TEXT_SIZE * 0.30;
    for ((part, _), flag) in segments.iter().zip(&typeset) {
        if *flag {
            if let Some(ext) = crate::math::inline_ext(ui, part.as_str(), INLINE_MATH) {
                ascent = ascent.max(ext.ascent + 1.0);
                descent = descent.max(ext.descent + 1.0);
            }
        }
    }
    let height = (ascent + descent).ceil();
    ui.row().w_fill().gap(0).children(|ui| {
        for ((part, math), flag) in segments.into_iter().zip(typeset) {
            if flag {
                crate::math::inline(ui, part.as_str(), INLINE_MATH, ascent, height);
            } else if math {
                // 认不出的写法（多行环境之外的东西）：仍按源码贴出来，别丢内容。
                ui.container(Style::column().pt((ascent - TEXT_BASELINE).max(0.0)))
                    .children(|ui| {
                        ui.text(part).mono().text_sm().text_color(theme.accent);
                    });
            } else {
                let pad = ascent - TEXT_BASELINE;
                if pad > 0.5 {
                    ui.container(Style::column().pt(pad)).children(|ui| {
                        ui.text(part).selectable();
                    });
                } else {
                    ui.text(part).selectable();
                }
            }
        }
    });
}

/// 正文的字号与基线（cpui 的 `TOP_TO_BASELINE` 是 0.85，与 `math` 同口径）。
const TEXT_SIZE: f32 = 14.0;
const TEXT_BASELINE: f32 = TEXT_SIZE * 0.85;
/// 行内公式的字号：比正文略大一点点，上下标才看得清，又不至于把行撑开。
const INLINE_MATH: f32 = 15.0;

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
