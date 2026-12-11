//! Markdown 渲染：把解析结果摊成 cpui 组件。
//!
//! cpui 的文本只有一种样式，所以「富文本」靠的是结构：标题用字号，代码块用等宽 + 底色，
//! 引用用底纹，表格用对齐的空格。行内标记在 `markdown` 解析时已经剥掉了。
//!
//! 解析很贵（整段扫一遍、逐行切标记），而一帧要画的不止一块，滚动时同一段每帧都要重画。
//! 所以这里给出 [`Markdown`]：解析 + 代码块高亮切段的结果，缓存一份反复用，
//! 只有文本真的变了才重算（缓存在 [`crate::visual`] 里按块版本管）。

use cpui::{IconName, Style, Ui};

use crate::highlight;
use crate::ink;
use crate::markdown::{self, Md};

/// 代码块最多画多少行（超出的折成一行提示）。
const CODE_LIMIT: usize = 60;

/// 一段解析好的正文：块列表 + 每个代码块切好的高亮片段。
///
/// 两样分开存是为了「解析一次，反复画」：`Md::Code` 里的行走线地切颜色，每帧重切一遍
/// 就是几十个短字符串的分配，而它们只跟文本有关。
pub struct Markdown {
    blocks: Vec<Md>,
    /// 与 `blocks` 一一对应：代码块是逐行切好的高亮片段，其余是空表。
    code: Vec<Vec<Vec<(String, highlight::Kind)>>>,
}

impl Markdown {
    /// 解析一段 Markdown，并把代码块的高亮一次切好。
    pub fn parse(text: &str) -> Markdown {
        let blocks = markdown::parse(text);
        let code = blocks
            .iter()
            .map(|block| match block {
                Md::Code { lines, .. } => lines
                    .iter()
                    .take(CODE_LIMIT)
                    .map(|line| highlight::split(line))
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        Markdown { blocks, code }
    }

    /// 画出来。
    ///
    /// 块与块之间靠「上内边距」分档：标题大、正文小、围栏块（代码/表格/引用/公式）中等。
    /// 父容器只给了 6px 的 `gap`，标题与上一块的 6px 读起来是粘连的。
    pub fn draw(&self, ui: &mut Ui<'_>) {
        for (index, block) in self.blocks.iter().enumerate() {
            let pad = top_pad(index, block);
            let spans = self.code.get(index);
            if pad <= 0.0 {
                block_ui(ui, block, spans);
                continue;
            }
            ui.container(Style::column().w_fill().pt(pad))
                .children(|ui| block_ui(ui, block, spans));
        }
    }

    /// 解析出来多少块（测试用）。
    #[cfg(test)]
    pub fn block_count(&self) -> usize {
        self.blocks.len()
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
fn block_ui(ui: &mut Ui<'_>, block: &Md, spans: Option<&Vec<Vec<(String, highlight::Kind)>>>) {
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
                let pad = "  ".repeat((*indent).min(4));
                // 任务项画成 cpui 的图标（方框勾 / 空圈），不再把 `[x]` 或 `▣` 原样
                // 留在句首：字形由图标集给，缩放与基线不跟着字体走。
                let done = *task == Some(true);
                ui.row().w_fill().gap(4).children(|ui| {
                    if !pad.is_empty() {
                        ui.text(pad.clone()).selectable();
                    }
                    match task {
                        Some(_) => {
                            // 图标压 3px 才和第一行正文的基线齐平（行高比图标高）。
                            ui.container(Style::column().pt(3.0)).children(|ui| {
                                ui.icon(if done {
                                    IconName::SquareCheck
                                } else {
                                    IconName::Circle
                                })
                                .size(14.0)
                                .text_color(if done {
                                    ink::on(&theme, theme.background, theme.success)
                                } else {
                                    theme.muted_foreground
                                });
                            });
                            ui.text(" ").text_sm();
                        }
                        None => {
                            ui.text("• ").text_sm().muted();
                        }
                    }
                    inline(ui, body.as_str());
                });
            }
        }
        Md::Ordered(items) => {
            for (indent, number, body) in items {
                let pad = "  ".repeat((*indent).min(4));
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
                for (index, line) in lines.iter().take(shown).enumerate() {
                    match spans.and_then(|spans| spans.get(index)) {
                        Some(spans) => code_spans(ui, spans),
                        // 缓存缺了这一行（不该发生）：退回现切一遍，内容不能丢。
                        None => code_line(ui, line),
                    }
                }
                if lines.len() > shown {
                    ui.text(format_args!("… 还有 {} 行", lines.len() - shown))
                        .text_sm()
                        .muted();
                }
            });
        }
        Md::Table { head, rows } => {
            // 真表格（`table`）：列头、行分隔、列宽都交给组件，不再手工补空格对齐。
            // 列数取表头与各行里最宽的那一行：`table` 在 debug 下会因为「行里的格子
            // 数与列数不等」直接断言，所以两边都补齐。
            let columns = head
                .len()
                .max(rows.iter().map(Vec::len).max().unwrap_or(0))
                .max(1);
            let mut titles = head.clone();
            titles.resize(columns, String::new());
            let columns_spec: Vec<cpui::TableColumn> = titles
                .iter()
                .map(|title| cpui::TableColumn::new(title.as_str()).w_fill())
                .collect();
            let _ = ui.table(&columns_spec, rows.len()).show(|row, index| {
                for column in 0..columns {
                    row.text(rows[index].get(column).map(String::as_str).unwrap_or(""));
                }
            });
        }
        Md::Rule => {
            ui.separator();
        }
        Md::Math(body) => {
            // 真的排出来：分式、根号、上下标都是自己画的位置，不再是等宽源码。
            // 只留一条左侧的细竖线当「这是公式」的记号，不套背景框。
            ui.row().w_fill().gap(10).children(|ui| {
                ui.container(Style::column().w(2.0).h_fill().bg(theme.accent.alpha(0.45)));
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
        .map(|(part, math)| {
            *math && crate::math::is_typesettable(part) && crate::math::has_2d(part)
        })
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

/// 一行代码，片段已经切好（缓存里拿的）：这里只上色，不再重新分词。
fn code_spans(ui: &mut Ui<'_>, spans: &[(String, highlight::Kind)]) {
    let theme = ui.theme();
    if spans.is_empty() {
        ui.text(" ").mono().text_sm();
        return;
    }
    ui.row().w_fill().gap(0).children(|ui| {
        for (text, kind) in spans {
            ui.text(text)
                .mono()
                .text_sm()
                .text_color(highlight::color(*kind, &theme));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 缓存里的高亮片段和现切的一致：留着这条，缓存与直绘两条路才不会各说各话。
    #[test]
    fn cached_code_spans_match_a_fresh_split() {
        let markdown =
            Markdown::parse("说明\n\n```rust\nlet a = 1; // 注释\n\nfn main() {}\n```\n");
        let spans = markdown.code.get(1).expect("第二块是代码块");
        assert_eq!(spans.len(), 3, "两行代码 + 一行空行");
        assert_eq!(spans[0], highlight::split("let a = 1; // 注释"));
        assert!(spans[1].is_empty(), "空行没有片段，画的时候补一个空格占位");
        assert_eq!(markdown.block_count(), 2);
    }

    /// 超过上限的代码不再切：切了也画不出来，白花一次分词。
    #[test]
    fn spans_stop_at_the_draw_limit() {
        let code = (0..(CODE_LIMIT + 10))
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let markdown = Markdown::parse(&format!("```\n{code}\n```\n"));
        assert_eq!(markdown.code[0].len(), CODE_LIMIT);
    }
}
