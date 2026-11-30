//! 整页视图：会话列表、设置、子代理与后台任务。
//!
//! 与 `ui` 的分工：`ui` 画对话那条主链路，这里画侧栏切出来的三个整页。
//! 同样只读数据、只回动作，不碰后端。

use cpui::{IconName, Style, Ui};

/// 整页视图由侧栏切换。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Chat,
    Sessions,
    Settings,
    Tasks,
}

/// 会话页点出来的动作。
pub enum SessionsAction {
    None,
    Refresh,
    New,
    Switch(String),
    Rename(String),
}

/// 设置页点出来的动作。
pub enum SettingsAction {
    None,
    Refresh,
    Approval(String),
    Effort(String),
}

/// 任务页点出来的动作。
pub enum TasksAction {
    None,
    Refresh,
    Cancel(String),
}

/// 会话页：列表 + 新建 + 重命名。
pub fn sessions(
    ui: &mut Ui<'_>,
    rows: &[(String, String, String, u64, bool)],
    rename_draft: &mut String,
) -> SessionsAction {
    let theme = ui.theme();
    let mut action = SessionsAction::None;
    ui.column().fill().p(24).gap(12).children(|ui| {
        ui.row().w_fill().items_center().gap(10).children(|ui| {
            ui.heading("会话");
            ui.spacer();
            if ui.button("刷新").small().icon(IconName::Refresh).clicked() {
                action = SessionsAction::Refresh;
            }
            if ui
                .button("新建")
                .small()
                .primary()
                .icon(IconName::Plus)
                .clicked()
            {
                action = SessionsAction::New;
            }
        });
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let _ = ui.text_input(rename_draft).placeholder("重命名当前会话");
            if ui.button("保存").small().clicked() {
                let title = rename_draft.trim().to_string();
                if !title.is_empty() {
                    action = SessionsAction::Rename(title);
                }
            }
        });
        ui.separator();

        if rows.is_empty() {
            ui.empty("还没有会话记录").icon(IconName::FileText);
        }
        for (id, title, updated, messages, current) in rows {
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                ui.text(if *current { "●" } else { "○" })
                    .text_sm()
                    .text_color(if *current {
                        theme.accent
                    } else {
                        theme.muted_foreground
                    });
                ui.text(title.as_str()).text_sm().truncate();
                ui.spacer();
                ui.text(format_args!("{updated} · {messages} 条"))
                    .text_sm()
                    .muted();
                if ui.button("切换").small().clicked() {
                    action = SessionsAction::Switch(id.clone());
                }
            });
            ui.separator();
        }
    });
    action
}

/// 设置页：审批模式、推理强度与运行期快照。
pub fn settings(
    ui: &mut Ui<'_>,
    approval: &str,
    effort: &str,
    model: &str,
    snapshot: &str,
) -> SettingsAction {
    let theme = ui.theme();
    let mut action = SettingsAction::None;
    ui.column().fill().p(24).gap(12).children(|ui| {
        ui.row().w_fill().items_center().gap(10).children(|ui| {
            ui.heading("设置");
            ui.spacer();
            if ui
                .button("重新读取")
                .small()
                .icon(IconName::Refresh)
                .clicked()
            {
                action = SettingsAction::Refresh;
            }
        });
        ui.text(format_args!("当前模型：{model}")).text_sm().muted();
        ui.separator();

        ui.text("审批模式").text_sm().muted();
        ui.row().gap(8).children(|ui| {
            for mode in ["auto", "manual", "review"] {
                let mut button = ui.button(mode).small();
                if mode == approval {
                    button = button.primary();
                }
                if button.clicked() {
                    action = SettingsAction::Approval(mode.to_string());
                }
            }
        });

        ui.text("推理强度").text_sm().muted();
        ui.row().gap(8).children(|ui| {
            for level in ["low", "medium", "high"] {
                let mut button = ui.button(level).small();
                if level == effort {
                    button = button.primary();
                }
                if button.clicked() {
                    action = SettingsAction::Effort(level.to_string());
                }
            }
        });

        ui.separator();
        ui.text("运行期快照").text_sm().muted();
        ui.container(
            Style::column()
                .w_fill()
                .p(10)
                .max_h(380)
                .bg(theme.muted)
                .rounded(theme.radius_sm)
                .overflow_hidden(),
        )
        .children(|ui| {
            ui.text(snapshot).mono().text_sm();
        });
    });
    action
}

/// 任务页：子代理与后台任务。
pub fn tasks(ui: &mut Ui<'_>, rows: &[(String, String, String, String, bool)]) -> TasksAction {
    let theme = ui.theme();
    let mut action = TasksAction::None;
    ui.column().fill().p(24).gap(12).children(|ui| {
        ui.row().w_fill().items_center().gap(10).children(|ui| {
            ui.heading("子代理与后台任务");
            ui.spacer();
            if ui.button("刷新").small().icon(IconName::Refresh).clicked() {
                action = TasksAction::Refresh;
            }
        });
        ui.separator();
        if rows.is_empty() {
            ui.empty("没有在跑的子代理或后台任务")
                .icon(IconName::PanelRight);
        }
        for (id, title, state, detail, cancellable) in rows {
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                ui.text(title.as_str()).text_sm().truncate();
                ui.spacer();
                ui.text(state.as_str()).text_sm().text_color(theme.accent);
                if *cancellable && ui.button("取消").small().danger().clicked() {
                    action = TasksAction::Cancel(id.clone());
                }
            });
            if !detail.is_empty() {
                ui.text(detail.as_str()).text_sm().muted().truncate();
            }
            ui.separator();
        }
    });
    action
}
