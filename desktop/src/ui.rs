//! 外壳：侧栏、顶栏、底部一行。
//!
//! 这里不持有状态，也不发命令：数据由 `app` 传入，用户动作以返回值交回去。

use cpui::{IconName, Ui};

use crate::app::{Meta, Usage};
use crate::views::View;

/// 侧栏：品牌、四个入口、工作区 / 模型 / 会话、用量。
pub fn sidebar(
    ui: &mut Ui<'_>,
    meta: &Meta,
    usage: &Usage,
    todo: &[(String, bool)],
    running: bool,
    view: View,
) -> Option<View> {
    let theme = ui.theme();
    let mut next = None;
    ui.column()
        .w(250)
        .h_fill()
        .p(16)
        .gap(10)
        .bg(theme.surface)
        .children(|ui| {
            ui.row().gap(8).items_center().children(|ui| {
                ui.icon(IconName::Terminal);
                ui.heading("OmniCrawl");
            });
            ui.text(format_args!("Desktop {}", env!("CARGO_PKG_VERSION")))
                .text_sm()
                .muted();

            ui.separator();
            for (target, label, icon) in [
                (View::Chat, "对话", IconName::MessageSquare),
                (View::Sessions, "会话", IconName::FileText),
                (View::Settings, "设置", IconName::Settings),
                (View::Tasks, "任务", IconName::PanelRight),
            ] {
                let mut button = ui.button(label).icon(icon).small().w_fill();
                if target == view {
                    button = button.primary();
                }
                if button.clicked() {
                    next = Some(target);
                }
            }

            ui.separator();
            ui.text("工作区").text_sm().muted();
            ui.text(meta.workspace.as_str()).text_sm().truncate();
            ui.text("模型").text_sm().muted();
            ui.text(meta.model.as_str()).text_sm();
            ui.text("会话").text_sm().muted();
            ui.text(if meta.session.is_empty() {
                "（内核未返回会话 ID）"
            } else {
                meta.session.as_str()
            })
            .text_sm()
            .mono();

            ui.separator();
            ui.text("本轮用量").text_sm().muted();
            ui.text(format_args!("输入 {} · 输出 {}", usage.input, usage.output))
                .text_sm();
            ui.text(usage.rate_line()).text_sm().muted();

            // 任务清单放侧栏（TUI 也是侧面板），免得把输入区顶高。
            if !todo.is_empty() {
                let done = todo.iter().filter(|(_, ok)| *ok).count();
                ui.separator();
                ui.text(format_args!("任务清单 {done}/{}", todo.len()))
                    .text_sm()
                    .muted();
                for (step, completed) in todo.iter().take(6) {
                    ui.text(format_args!(
                        "{} {step}",
                        if *completed { "▣" } else { "▢" }
                    ))
                    .text_sm()
                    .truncate()
                    .text_color(if *completed {
                        // 侧栏底色是 surface：浅色主题的原样绿只有 3 左右，压一下才够读。
                        crate::ink::on(&theme, theme.surface, theme.success)
                    } else {
                        theme.muted_foreground
                    });
                }
                if todo.len() > 6 {
                    ui.text(format_args!("… 还有 {} 条", todo.len() - 6))
                        .text_sm()
                        .muted();
                }
            }

            ui.spacer();
            ui.text(if running { "回合进行中" } else { "空闲" })
                .text_sm()
                .text_color(if running {
                    theme.accent
                } else {
                    theme.muted_foreground
                });
        });
    next
}

/// 顶栏：模型、状态、审批模式与取消。返回是否点了取消。
pub fn header(ui: &mut Ui<'_>, meta: &Meta, status: &str, running: bool, approval: &str) -> bool {
    let theme = ui.theme();
    let mut cancel = false;
    ui.row()
        .w_fill()
        .px(20)
        .py(12)
        .gap(10)
        .items_center()
        .bg(theme.surface)
        .children(|ui| {
            ui.text(if meta.model.is_empty() {
                "未配置模型"
            } else {
                meta.model.as_str()
            })
            .text_sm();
            ui.text("·").text_sm().muted();
            ui.text(status).text_sm().muted();
            ui.text("·").text_sm().muted();
            ui.text(format_args!("审批 {approval}")).text_sm().muted();
            if !meta.mode.is_empty() {
                ui.text(format_args!("· {} 模式", meta.mode))
                    .text_sm()
                    .text_color(theme.accent);
            }
            ui.spacer();
            if running && ui.button("取消").small().danger().clicked() {
                cancel = true;
            }
        });
    cancel
}

/// 底部一行：遥测、工作区、版本。
pub fn footer(ui: &mut Ui<'_>, meta: &Meta, usage: &Usage) {
    let theme = ui.theme();
    ui.row()
        .w_fill()
        .px(20)
        .py(6)
        .gap(10)
        .items_center()
        .children(|ui| {
            ui.text(usage.rate_line()).text_sm().muted();
            ui.text("*").text_sm().muted();
            ui.text(meta.workspace.as_str()).text_sm().truncate();
            ui.spacer();
            ui.text(format_args!("v{}", env!("CARGO_PKG_VERSION")))
                .text_sm()
                .text_color(theme.muted_foreground);
        });
}
