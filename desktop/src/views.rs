//! 整页视图：会话列表、设置（六栏）、子代理与后台任务。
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
    Delete(String),
}

/// 设置页的六栏。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Runtime,
    Models,
    Mcp,
    Skills,
    Projects,
    Diagnostics,
}

impl SettingsTab {
    pub const ALL: [SettingsTab; 6] = [
        SettingsTab::Runtime,
        SettingsTab::Models,
        SettingsTab::Mcp,
        SettingsTab::Skills,
        SettingsTab::Projects,
        SettingsTab::Diagnostics,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SettingsTab::Runtime => "运行期",
            SettingsTab::Models => "模型",
            SettingsTab::Mcp => "MCP",
            SettingsTab::Skills => "Skills",
            SettingsTab::Projects => "项目",
            SettingsTab::Diagnostics => "诊断",
        }
    }
}

/// 设置页的数据包：一次传进去，省得参数排到十几个。
pub struct SettingsData<'a> {
    pub tab: SettingsTab,
    pub approval: &'a str,
    pub effort: &'a str,
    pub model: &'a str,
    pub snapshot: &'a str,
    pub mcp: &'a str,
    pub diagnostics: &'a str,
    pub models: &'a [(String, String, String)],
    pub skills: &'a [(String, String)],
    pub projects: &'a [(String, String, bool)],
}

/// 设置页点出来的动作。
pub enum SettingsAction {
    None,
    Tab(SettingsTab),
    Refresh,
    Approval(String),
    Effort(String),
    CleanMemory,
}

/// 任务页点出来的动作。
pub enum TasksAction {
    None,
    Refresh,
    Cancel(String),
}

/// 会话页：列表 + 新建 + 重命名 + 删除（删除要连按两次）。
pub fn sessions(
    ui: &mut Ui<'_>,
    rows: &[(String, String, String, u64, bool)],
    rename_draft: &mut String,
    pending_delete: Option<&str>,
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
            let confirming = pending_delete == Some(id.as_str());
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
                if *current {
                    ui.text("当前").text_sm().text_color(theme.accent);
                }
                if ui.button("切换").small().clicked() {
                    action = SessionsAction::Switch(id.clone());
                }
                // 删除要两下：先变成「确认删除」，再点才真删。
                let label = if confirming { "确认删除" } else { "删除" };
                let mut button = ui.button(label).small();
                if confirming {
                    button = button.danger();
                }
                if button.clicked() {
                    action = SessionsAction::Delete(id.clone());
                }
            });
            ui.separator();
        }
    });
    action
}

/// 设置页：六个分栏，内容随分栏切换。
pub fn settings(ui: &mut Ui<'_>, data: &SettingsData<'_>) -> SettingsAction {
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

        ui.row().w_fill().gap(6).children(|ui| {
            for tab in SettingsTab::ALL {
                let mut button = ui.button(tab.label()).small();
                if tab == data.tab {
                    button = button.primary();
                }
                if button.clicked() {
                    action = SettingsAction::Tab(tab);
                }
            }
        });
        ui.text(format_args!("当前模型：{}", data.model))
            .text_sm()
            .muted();
        ui.separator();

        match data.tab {
            SettingsTab::Runtime => {
                ui.text("审批模式").text_sm().muted();
                ui.row().gap(8).children(|ui| {
                    for mode in ["auto", "manual", "review"] {
                        let mut button = ui.button(mode).small();
                        if mode == data.approval {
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
                        if level == data.effort {
                            button = button.primary();
                        }
                        if button.clicked() {
                            action = SettingsAction::Effort(level.to_string());
                        }
                    }
                });

                ui.row().gap(8).items_center().children(|ui| {
                    if ui.button("清理记忆").small().clicked() {
                        action = SettingsAction::CleanMemory;
                    }
                    ui.text("只清可重建的派生记忆，原始会话不动。")
                        .text_sm()
                        .muted();
                });

                ui.separator();
                ui.text("运行期快照").text_sm().muted();
                text_box(ui, data.snapshot, 300.0);
            }
            SettingsTab::Models => {
                ui.text("模型目录（当前模型在顶栏显示；切换请在 TUI 或配置文件里改）")
                    .text_sm()
                    .muted();
                if data.models.is_empty() {
                    ui.empty("没有读到模型目录").icon(IconName::Sparkle);
                }
                for (id, name, provider) in data.models {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.text(name.as_str()).text_sm().truncate();
                        ui.spacer();
                        ui.text(provider.as_str()).text_sm().muted();
                        ui.text(id.as_str()).mono().text_sm().muted();
                    });
                    ui.separator();
                }
            }
            SettingsTab::Mcp => {
                ui.text("MCP 状态").text_sm().muted();
                if data.mcp.is_empty() {
                    ui.empty("还没有读到 MCP 状态").icon(IconName::PanelRight);
                }
                text_box(ui, data.mcp, 380.0);
            }
            SettingsTab::Skills => {
                ui.text(format_args!("已装载 {} 个 Skill", data.skills.len()))
                    .text_sm()
                    .muted();
                if data.skills.is_empty() {
                    ui.empty("没有读到 Skill").icon(IconName::Sparkle);
                }
                for (name, detail) in data.skills {
                    ui.text(name.as_str()).text_sm().font_bold();
                    if !detail.is_empty() {
                        ui.text(detail.as_str()).text_sm().muted().truncate();
                    }
                    ui.separator();
                }
            }
            SettingsTab::Projects => {
                ui.text("项目（工作区）。当前工作区在底栏显示；切换请在 TUI 里做。")
                    .text_sm()
                    .muted();
                if data.projects.is_empty() {
                    ui.empty("没有登记过项目").icon(IconName::FileText);
                }
                for (name, path, current) in data.projects {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.text(if *current { "●" } else { "○" })
                            .text_sm()
                            .text_color(if *current {
                                theme.accent
                            } else {
                                theme.muted_foreground
                            });
                        ui.text(name.as_str()).text_sm().truncate();
                        ui.spacer();
                        ui.text(path.as_str()).mono().text_sm().muted().truncate();
                    });
                    ui.separator();
                }
            }
            SettingsTab::Diagnostics => {
                ui.text("当前会话诊断").text_sm().muted();
                if data.diagnostics.is_empty() {
                    ui.empty("还没有读到诊断信息").icon(IconName::FileText);
                }
                text_box(ui, data.diagnostics, 420.0);
            }
        }
    });
    action
}

/// 一块等宽的只读文本（上限 `max_h`）。
///
/// 注意：不加 `overflow_hidden`——cpui 里它会把容器高度压扁，多行只剩一行。
fn text_box(ui: &mut Ui<'_>, text: &str, max_h: f32) {
    let theme = ui.theme();
    ui.container(
        Style::column()
            .w_fill()
            .p(10)
            .max_h(max_h)
            .bg(theme.muted)
            .rounded(theme.radius_sm),
    )
    .children(|ui| {
        ui.text(text).mono().text_sm();
    });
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
