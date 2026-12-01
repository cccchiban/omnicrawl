//! 整页视图：会话列表、设置（八栏）、子代理与后台任务。
//!
//! 与 `ui` 的分工：`ui` 画对话那条主链路，这里画侧栏切出来的三个整页。
//! 同样只读数据、只回动作，不碰后端。

use cpui::{Appearance, IconName, Style, Ui};

use crate::configview::{self, ConfigSection};
use crate::entityview;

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

/// 设置页的分栏。
///
/// 前八栏是拼装好的东西（运行期、模型、工具开关、提示词、MCP、Skills、项目、诊断）；
/// 后面用 `Config(段名)` 覆盖 TUI 那 24 页里所有的纯配置页——每一栏就是把
/// `config.toml` 的一个段逐键铺开。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Runtime,
    Models,
    Tools,
    Prompt,
    Mcp,
    Skills,
    Projects,
    Diagnostics,
    Config(&'static str),
    /// 结构化清单（模型库 / 渠道 / 向量 / 重排序 / 决策 / TTS）。
    Entities(&'static str),
}

impl SettingsTab {
    pub const BASE: [SettingsTab; 8] = [
        SettingsTab::Runtime,
        SettingsTab::Models,
        SettingsTab::Tools,
        SettingsTab::Prompt,
        SettingsTab::Mcp,
        SettingsTab::Skills,
        SettingsTab::Projects,
        SettingsTab::Diagnostics,
    ];

    pub fn label(self) -> String {
        match self {
            SettingsTab::Runtime => "运行期".to_string(),
            SettingsTab::Models => "模型".to_string(),
            SettingsTab::Tools => "工具".to_string(),
            SettingsTab::Prompt => "提示词".to_string(),
            SettingsTab::Mcp => "MCP".to_string(),
            SettingsTab::Skills => "Skills".to_string(),
            SettingsTab::Projects => "项目".to_string(),
            SettingsTab::Diagnostics => "诊断".to_string(),
            SettingsTab::Config(key) => format!("配置·{}", configview::section_label(key)),
            SettingsTab::Entities(key) => entityview::COLLECTIONS
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, label)| (*label).to_string())
                .unwrap_or_else(|| key.to_string()),
        }
    }

    /// `--snapshot settings:<名字>` 用的短名：`config:<段名>` 落到配置栏。
    pub fn key(self) -> String {
        match self {
            SettingsTab::Runtime => "runtime".to_string(),
            SettingsTab::Models => "models".to_string(),
            SettingsTab::Tools => "tools".to_string(),
            SettingsTab::Prompt => "prompt".to_string(),
            SettingsTab::Mcp => "mcp".to_string(),
            SettingsTab::Skills => "skills".to_string(),
            SettingsTab::Projects => "projects".to_string(),
            SettingsTab::Diagnostics => "diagnostics".to_string(),
            SettingsTab::Config(key) => format!("config:{key}"),
            SettingsTab::Entities(key) => format!("entities:{key}"),
        }
    }

    /// 解析 `--snapshot settings:<名字>`；认不出时返回 `None`。
    pub fn parse(name: &str) -> Option<SettingsTab> {
        if let Some(section) = name.strip_prefix("config:") {
            return configview::SECTIONS
                .iter()
                .find(|(key, _)| *key == section)
                .map(|(key, _)| SettingsTab::Config(key));
        }
        if let Some(collection) = name.strip_prefix("entities:") {
            return entityview::COLLECTIONS
                .iter()
                .find(|(key, _)| *key == collection)
                .map(|(key, _)| SettingsTab::Entities(key));
        }
        SettingsTab::BASE
            .iter()
            .copied()
            .find(|tab| tab.key() == name)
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
    pub tool_switches: &'a [(String, bool)],
    /// 提示词附加段的可变草稿（输入框直接改它）。
    pub prompt_append: &'a mut String,
    /// `config.toml` 的段快照（配置栏用）。
    pub config: &'a [ConfigSection],
    /// 配置栏顶部的说明（沙盒会带一行「当前实际能力」）。
    pub config_note: &'a str,
    /// 正在编辑的那一行：(点分键, 草稿)。
    pub config_edit: &'a mut Option<(String, String)>,
    /// 六份结构化清单（模型库 / 渠道 / 向量 / 重排序 / 决策 / TTS），拉的哪份是哪份。
    pub entities: &'a [entityview::Pane],
    /// 正在编辑的对象表单。
    pub entity_draft: &'a mut Option<entityview::Draft>,
    /// 上一次写清单的错误（成功时清空）。
    pub entity_error: &'a str,
    /// 已经点过一次「删」、等第二次确认的那一条（清单键）。
    pub entity_pending: &'a mut Option<String>,
    /// 正在提交（按钮显示「保存中…」）。
    pub entity_busy: bool,
    /// 托盘状态一行（已挂上 / 启动中 / 失败 / 该平台没有）。
    pub tray: &'a str,
    /// 是否已登记开机自启（读注册表现状，不读本实例记忆）。
    pub autostart: bool,
    /// 自部署决策服务现状一行。
    pub onejev: &'a str,
    /// 启动期外部服务的日志（逐条）。
    pub boot: &'a [String],
    /// 在途的权重下载：比例（总量未知时为 None）+ 一行文案；没有下载时为 None。
    pub download: Option<(Option<f32>, String)>,
    /// 当前外观（跟随系统 / 浅色 / 深色）。这一项只活在进程里，不写配置文件。
    pub appearance: Appearance,
}

/// 设置页点出来的动作。
pub enum SettingsAction {
    None,
    Tab(SettingsTab),
    Refresh,
    /// 换外观：跟随系统 / 浅色 / 深色。
    Appearance(Appearance),
    Approval(String),
    Effort(String),
    CleanMemory,
    /// 切到某个模型。
    SwitchModel(String),
    /// 切到某个工作区。
    SwitchWorkspace(String),
    /// 翻一个工具开关。
    ToggleTool { name: String, enabled: bool },
    /// 保存提示词附加段。
    SavePrompt,
    /// 配置栏：翻一个布尔值。
    ConfigToggle { section: &'static str, key: String, value: bool },
    /// 配置栏：开始编辑一行（非布尔）。
    ConfigEdit { key: String, value: String },
    /// 配置栏：提交编辑。
    ConfigSave,
    /// 配置栏：放弃编辑。
    ConfigCancel,
    /// 清单：重新读这份清单。
    EntityRefresh(&'static str),
    /// 清单：新开一张表单。
    EntityNew(&'static str),
    /// 清单：改某一条。
    EntityEdit { collection: &'static str, key: String },
    /// 清单：提交表单。
    EntitySave,
    /// 清单：丢弃表单。
    EntityCancel,
    /// 清单：删某一条。
    EntityDelete { collection: &'static str, key: String },
    /// 清单：第一次点删，只挂起等确认。
    EntityArmDelete { key: String },
    /// 清单：把某一条设成当前。
    EntityActivate { collection: &'static str, key: String },
    /// 系统集成：翻开机自启。
    ToggleAutostart,
    /// 系统集成：下载当前那一档的 OneJev 权重。
    FetchModel,
    /// 系统集成：立刻把三条外部服务准备一次。
    RunBoot,
}

/// 任务页点出来的动作。
pub enum TasksAction {
    None,
    Refresh,
    Cancel(String),
    /// 另开一个独立窗口（对齐 TUI 「子代理独立控制台」那条路）。
    OpenWindow,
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

/// 设置页：分栏，内容随分栏切换。
///
/// 取 `&mut SettingsData` 是因为「提示词」栏要直接编辑附加段草稿。
pub fn settings(ui: &mut Ui<'_>, data: &mut SettingsData<'_>) -> SettingsAction {
    let theme = ui.theme();
    let mut action = SettingsAction::None;
    // 这一页现在会很长（标签两行 + 六栏对象清单 + 表单），必须能滚：不滚动的话
    // 超出一屏的部分在 cpui 里既看不到也点不到。
    ui.scroll().fill().p(24).gap(12).children(|ui| {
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
            for tab in SettingsTab::BASE {
                let mut button = ui.button(tab.label()).small();
                if tab == data.tab {
                    button = button.primary();
                }
                if button.clicked() {
                    action = SettingsAction::Tab(tab);
                }
            }
        });
        // 结构化清单单独一行：和「配置·段」不是一类东西（那边是叶子，这边是对象）。
        ui.row().w_fill().gap(6).children(|ui| {
            for (collection, label) in entityview::COLLECTIONS {
                let mut button = ui.button(label).small();
                if matches!(data.tab, SettingsTab::Entities(current) if current == collection) {
                    button = button.primary();
                }
                if button.clicked() {
                    action = SettingsAction::Tab(SettingsTab::Entities(collection));
                }
            }
        });
        // 配置段单独一行：25 个段和 8 个拼装栏混在一起会挤成一团。每行 8 个。
        for chunk in configview::SECTIONS.chunks(8) {
            ui.row().w_fill().gap(6).children(|ui| {
                for (key, label) in chunk {
                    let mut button = ui.button(*label).small();
                    if matches!(data.tab, SettingsTab::Config(current) if current == *key) {
                        button = button.primary();
                    }
                    if button.clicked() {
                        action = SettingsAction::Tab(SettingsTab::Config(key));
                    }
                }
            });
        }
        ui.text(format_args!("当前模型：{}", data.model))
            .text_sm()
            .muted();
        // 外观跟「当前模型」一样属于全局设置，放在分栏内容之外，任何一栏都点得到。
        ui.row().gap(8).items_center().children(|ui| {
            ui.text("外观").text_sm().muted();
            for (mode, label) in [
                (Appearance::System, "跟随系统"),
                (Appearance::Light, "浅色"),
                (Appearance::Dark, "深色"),
            ] {
                let mut button = ui.button(label).small();
                if mode == data.appearance {
                    button = button.primary();
                }
                if button.clicked() {
                    action = SettingsAction::Appearance(mode);
                }
            }
            ui.text("跟随系统时，改 Windows 的浅色/深色这里会立刻跟着变；后两项固定住，只影响本次运行。")
                .text_sm()
                .muted();
        });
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
                ui.text("点「切换」换模型：同网关下的模型沿用当前端点，配置过渠道的走渠道凭据。")
                    .text_sm()
                    .muted();
                if data.models.is_empty() {
                    ui.empty("没有读到模型目录").icon(IconName::Sparkle);
                }
                let mut sorted: Vec<&(String, String, String)> = data.models.iter().collect();
                sorted.sort_by(|left, right| left.0.cmp(&right.0));
                for (id, name, provider) in sorted {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        let current = id == data.model;
                        ui.text(if current { "●" } else { "○" })
                            .text_sm()
                            .text_color(if current {
                                theme.accent
                            } else {
                                theme.muted_foreground
                            });
                        ui.text(name.as_str()).text_sm().truncate();
                        ui.spacer();
                        ui.text(provider.as_str()).text_sm().muted();
                        ui.text(id.as_str()).mono().text_sm().muted().truncate();
                        if !current && ui.button("切换").small().clicked() {
                            action = SettingsAction::SwitchModel(id.clone());
                        }
                    });
                    ui.separator();
                }
            }
            SettingsTab::Tools => {
                let enabled = data.tool_switches.iter().filter(|(_, on)| *on).count();
                ui.text(format_args!(
                    "工具开关（{} 开 / {} 关）。翻一下即时重建工具表，不影响已进行的回合。",
                    enabled,
                    data.tool_switches.len().saturating_sub(enabled)
                ))
                .text_sm()
                .muted();
                if data.tool_switches.is_empty() {
                    ui.empty("没有读到 [tools] 配置").icon(IconName::Settings);
                }
                for (name, on) in data.tool_switches {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.text(name.as_str()).mono().text_sm();
                        ui.spacer();
                        // 开关本身就是状态：不再另画一个 ●/○，也不再有「关闭/开启」两种读法。
                        let mut enabled = *on;
                        if ui.switch(&mut enabled, "").changed() {
                            action = SettingsAction::ToggleTool {
                                name: name.clone(),
                                enabled,
                            };
                        }
                    });
                    ui.separator();
                }
            }
            SettingsTab::Prompt => {
                ui.text("提示词附加段：追加在装配好的 system prompt 之后，切会话、换工作区都会保留。")
                    .text_sm()
                    .muted();
                // 多行：这里是「一份附加段」，单行输入框一长就只剩半句，看不到自己写了什么。
                let _ = ui
                    .textarea(data.prompt_append)
                    .placeholder("例如：回答一律用中文，先说结论。")
                    .multiline(5);
                ui.row().gap(8).items_center().children(|ui| {
                    if ui.button("保存").small().primary().clicked() {
                        action = SettingsAction::SavePrompt;
                    }
                    ui.text(format_args!(
                        "当前 {} 字",
                        data.prompt_append.chars().count()
                    ))
                    .text_sm()
                    .muted();
                });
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
                ui.text("项目（工作区）。切换会按新根重起内核，会话不变。")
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
                        if !*current && ui.button("切到这里").small().clicked() {
                            action = SettingsAction::SwitchWorkspace(path.clone());
                        }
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
                ui.separator();

                // 系统集成：托盘、开机自启、本地决策服务。三者都读真实系统状态
                // （托盘线程的状态位、注册表、进程与磁盘），不是本实例自己的记忆。
                ui.text("系统集成").text_sm().muted();
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    ui.text("系统托盘").text_sm();
                    ui.spacer();
                    ui.text(data.tray).text_sm().muted();
                });
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    ui.text("开机自启").text_sm();
                    ui.spacer();
                    ui.text(if data.autostart {
                        "已登记（自启时 --minimized 直接进托盘）"
                    } else {
                        "未登记"
                    })
                    .text_sm()
                    .muted();
                    // 文案说明「按下去会发生什么」，别只写「关闭」——那会被读成关掉这一行。
                    if ui
                        .button(if data.autostart {
                            "取消自启"
                        } else {
                            "开启自启"
                        })
                        .small()
                        .clicked()
                    {
                        action = SettingsAction::ToggleAutostart;
                    }
                });
                ui.text("本地决策服务").text_sm();
                // 这行带绝对路径，别跟标题挤一行：单独铺一行再截断。
                ui.text(data.onejev).text_sm().mono().muted().truncate();
                // 权重下载：没在下载时给按钮，在下载时把比例与阶段铺在同一行。
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    match data.download.as_ref() {
                        Some((ratio, text)) => {
                            let fraction = (*ratio).unwrap_or(0.0);
                            let percent = (*ratio).map(|ratio| (ratio * 100.0).round() as i32);
                            match percent {
                                Some(percent) => {
                                    // 托盘图标是环，这里用一条细条：同一份比例，两种画法。
                                    let width = (ui.available_width() - 260.0).max(120.0);
                                    ui.progress(fraction as f64).w(width);
                                    ui.text(format!("{percent}%")).text_sm().mono();
                                }
                                None => {
                                    ui.text("准备中…").text_sm().muted();
                                }
                            }
                            ui.text(text.as_str()).text_sm().muted().truncate();
                        }
                        None => {
                            if ui.button("下载权重").small().clicked() {
                                action = SettingsAction::FetchModel;
                            }
                            ui.text("缺权重时自部署起不来；已就绪会直接跳过，中断后重跑接着下")
                                .text_sm()
                                .muted();
                        }
                    }
                });
                for line in data.boot {
                    ui.text(line.as_str()).text_sm().muted();
                }
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if ui.button("立即准备外部服务").small().clicked() {
                        action = SettingsAction::RunBoot;
                    }
                    ui.text("决策接口 / 抓取接口 / OneJev 自部署：已在跑就复用，不会起第二份")
                        .text_sm()
                        .muted();
                });
            }
            SettingsTab::Config(section) => {
                action = config_pane(ui, section, data);
            }
            SettingsTab::Entities(collection) => {
                match data.entities.iter().find(|item| item.collection == collection) {
                    Some(pane) => {
                        let pending = data.entity_pending.clone();
                        let picked = entityview::pane(
                            ui,
                            pane,
                            data.entity_draft.as_mut(),
                            data.entity_error,
                            data.entity_busy,
                            pending.as_deref(),
                        );
                        match picked {
                            entityview::Action::None => {}
                            entityview::Action::Refresh => {
                                action = SettingsAction::EntityRefresh(collection)
                            }
                            entityview::Action::New => action = SettingsAction::EntityNew(collection),
                            entityview::Action::Edit(key) => {
                                action = SettingsAction::EntityEdit { collection, key }
                            }
                            entityview::Action::Save => action = SettingsAction::EntitySave,
                            entityview::Action::Cancel => action = SettingsAction::EntityCancel,
                            entityview::Action::Delete(key) => {
                                action = SettingsAction::EntityDelete { collection, key }
                            }
                            entityview::Action::ArmDelete(key) => {
                                action = SettingsAction::EntityArmDelete { key }
                            }
                            entityview::Action::Activate(key) => {
                                action = SettingsAction::EntityActivate { collection, key }
                            }
                        }
                    }
                    None => {
                        ui.text("还没有读到这份清单").text_sm().muted();
                        if ui.button("读取").small().clicked() {
                            action = SettingsAction::EntityRefresh(collection);
                        }
                    }
                }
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

/// 配置栏：把 `config.toml` 的一个段逐键铺开。
///
/// 布尔值用开关拨；其余类型点「改」之后在顶部输入框里改，回车/保存才落盘——
/// 每行一个输入框会让 cpui 的焦点管理失控，而且一段里常有二十来行。
fn config_pane(ui: &mut Ui<'_>, section: &'static str, data: &mut SettingsData<'_>) -> SettingsAction {
    let theme = ui.theme();
    let mut action = SettingsAction::None;
    let rows = configview::section(data.config, section)
        .map(|found| found.rows.as_slice())
        .unwrap_or(&[]);
    // 先按共享借用取说明文本，再把 `config_edit` 的独占借用拿出来给闭包用。
    let note = data.config_note;
    let edit = &mut *data.config_edit;

    if !note.is_empty() {
        ui.text(note).text_sm().muted();
    }
    ui.text("布尔值直接拨开关；其余类型点「改」后编辑（回车即存）。凭据只会显示是否已配置。")
        .text_sm()
        .muted();

    if let Some((active_key, draft)) = edit.as_mut() {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text(active_key.as_str()).mono().text_sm();
            let _ = ui.text_input(draft).placeholder("新值，回车或点保存");
            // 输入框是单行的，回车不会换行，就直接当提交。
            if ui.key_pressed(cpui::Key::Enter) {
                action = SettingsAction::ConfigSave;
            }
            if ui.button("保存").small().primary().clicked() {
                action = SettingsAction::ConfigSave;
            }
            if ui.button("取消").small().clicked() {
                action = SettingsAction::ConfigCancel;
            }
        });
        ui.separator();
    }

    if rows.is_empty() {
        ui.empty("这一段还没有配置").icon(IconName::Settings);
        return action;
    }

    for row in rows {
        let editing = edit
            .as_ref()
            .map(|(key, _)| key == &row.key)
            .unwrap_or(false);
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            ui.text(row.key.as_str()).mono().text_sm().truncate();
            ui.spacer();
            if row.kind != "bool" {
                let shown = if row.value.is_empty() {
                    "（空）".to_string()
                } else {
                    row.value.clone()
                };
                ui.text(shown)
                    .text_sm()
                    .text_color(if row.secret {
                        theme.muted_foreground
                    } else {
                        theme.foreground
                    })
                    .truncate();
            }
            match row.kind.as_str() {
                "bool" => {
                    // 开关控件比「开启/关闭」按钮少一层歧义：拨到哪边就是哪边的状态。
                    let mut on = row.value == "开";
                    if ui.switch(&mut on, "").changed() {
                        action = SettingsAction::ConfigToggle {
                            section,
                            key: row.key.clone(),
                            value: on,
                        };
                    }
                }
                "table" => {}
                _ if editing => {}
                _ => {
                    if ui.button("改").small().clicked() {
                        action = SettingsAction::ConfigEdit {
                            key: row.key.clone(),
                            value: row.value.clone(),
                        };
                    }
                }
            }
        });
        ui.separator();
    }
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
            if ui.button("独立窗口").small().clicked() {
                action = TasksAction::OpenWindow;
            }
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
