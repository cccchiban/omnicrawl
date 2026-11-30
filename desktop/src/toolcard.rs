//! 对话块的渲染：用户气泡、助手 Markdown、提示、错误、工具卡（含 diff）。

use cpui::{IconName, Style, Ui};
use serde_json::Value;

use crate::chat::{Block, Kind};
use crate::diff::{self, Op};
use crate::render_md;

/// 审批弹层里的预览：能还原出 diff 就画 diff（改文件时更直观），否则回落成 JSON。
pub fn approval_preview(ui: &mut Ui<'_>, name: &str, arguments: &Value) {
    let theme = ui.theme();
    ui.container(
        Style::column()
            .w_fill()
            .p(10)
            .gap(2)
            .bg(theme.background)
            .rounded(theme.radius_sm),
    )
    .children(|ui| {
        if let Some(changes) = diff::for_tool(name, arguments) {
            ui.text(changes.path.as_str()).text_sm().mono().truncate();
            for op in changes.ops.iter().take(16) {
                let (prefix, color) = match op {
                    Op::Add(_) => ("+", theme.success),
                    Op::Del(_) => ("-", theme.danger),
                    Op::Same(_) => (" ", theme.muted_foreground),
                };
                let body = match op {
                    Op::Add(line) | Op::Del(line) | Op::Same(line) => line,
                };
                ui.text(format_args!("{prefix} {body}"))
                    .mono()
                    .text_sm()
                    .text_color(color);
            }
            if changes.ops.len() > 16 {
                ui.text(format_args!("… 还有 {} 行", changes.ops.len() - 16))
                    .text_sm()
                    .muted();
            }
        } else {
            let body = serde_json::to_string_pretty(arguments).unwrap_or_default();
            ui.text(body).mono().text_sm();
        }
    });
}

/// 画一块；返回被点击「详情」的工具块 id。
pub fn draw(ui: &mut Ui<'_>, block: &Block) -> Option<u64> {
    let theme = ui.theme();
    match block.kind {
        Kind::User => {
            ui.row().w_fill().justify_end().children(|ui| {
                ui.container(
                    Style::column()
                        .max_w(620)
                        .p(12)
                        .bg(theme.accent)
                        .rounded(theme.radius_lg),
                )
                .children(|ui| {
                    ui.text(block.text.as_str())
                        .text_color(theme.accent_foreground);
                });
            });
            None
        }
        Kind::Assistant => {
            ui.column().w_fill().gap(6).children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.icon(IconName::Sparkle);
                    ui.text("OmniCrawl").text_sm().muted();
                });
                render_md::draw(ui, block.text.as_str());
            });
            None
        }
        Kind::Notice => {
            ui.text(block.text.as_str())
                .text_sm()
                .muted()
                .text_color(theme.muted_foreground);
            None
        }
        Kind::Error => {
            ui.container(
                Style::column()
                    .w_fill()
                    .p(10)
                    .gap(4)
                    .bg(theme.danger.alpha(0.1))
                    .border(1, theme.danger.alpha(0.4))
                    .rounded(theme.radius),
            )
            .children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.icon(IconName::Warning);
                    ui.text("出错了").text_sm().text_color(theme.danger);
                });
                ui.text(block.text.as_str()).text_sm();
            });
            None
        }
        Kind::Tool => tool_card(ui, block),
    }
}

/// 工具卡：状态、名称、路径与 diff、展开后的参数与输出。
fn tool_card(ui: &mut Ui<'_>, block: &Block) -> Option<u64> {
    let theme = ui.theme();
    let tool = block.tool.as_ref()?;
    let mut toggle = None;
    let (label, color) = match tool.ok {
        None => ("执行中", theme.muted_foreground),
        Some(true) => ("完成", theme.success),
        Some(false) => ("失败", theme.danger),
    };
    ui.container(
        Style::column()
            .w_fill()
            .p(10)
            .gap(6)
            .bg(theme.muted)
            .border(1, theme.border)
            .rounded(theme.radius),
    )
    .children(|ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.icon(match tool.ok {
                None => IconName::Loader,
                Some(true) => IconName::Check,
                Some(false) => IconName::Close,
            });
            ui.text(tool.name.as_str()).mono().text_sm();
            ui.text(label).text_sm().text_color(color);
            ui.spacer();
            if ui
                .button(if tool.expanded { "收起" } else { "详情" })
                .small()
                .clicked()
            {
                toggle = Some(block.id);
            }
        });

        // 写文件 / 改文件：参数就够还原改动，不用等输出。
        if let Some(changes) = diff::for_tool(&tool.name, &tool.arguments) {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text(changes.path.as_str()).text_sm().mono().truncate();
                ui.text(format_args!("+{}", changes.added))
                    .text_sm()
                    .text_color(theme.success);
                ui.text(format_args!("-{}", changes.removed))
                    .text_sm()
                    .text_color(theme.danger);
            });
            let limit = if tool.expanded { 240 } else { 12 };
            // 这里不加 overflow_hidden：cpui 里它会把这个容器的高度压扁，行就只剩一行。
            ui.container(
                Style::column()
                    .w_fill()
                    .p(8)
                    .gap(2)
                    .bg(theme.background)
                    .rounded(theme.radius_sm),
            )
            .children(|ui| {
                for op in changes.ops.iter().take(limit) {
                    let (prefix, color) = match op {
                        Op::Add(_) => ("+", theme.success),
                        Op::Del(_) => ("-", theme.danger),
                        Op::Same(_) => (" ", theme.muted_foreground),
                    };
                    let body = match op {
                        Op::Add(line) | Op::Del(line) | Op::Same(line) => line,
                    };
                    ui.text(format_args!("{prefix} {body}"))
                        .mono()
                        .text_sm()
                        .text_color(color);
                }
                if changes.ops.len() > limit {
                    ui.text(format_args!("… 还有 {} 行", changes.ops.len() - limit))
                        .text_sm()
                        .muted();
                }
            });
        }

        if tool.expanded {
            let arguments = serde_json::to_string_pretty(&tool.arguments).unwrap_or_default();
            ui.text(arguments).mono().text_sm().muted();
            if !tool.output.is_empty() {
                ui.separator();
                ui.text(tool.output.as_str()).mono().text_sm();
            }
        }
    });
    toggle
}
