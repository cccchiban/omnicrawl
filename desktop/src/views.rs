//! 整页视图：会话列表、设置（十栏）、子代理与后台任务。
//!
//! 与 `ui` 的分工：`ui` 画对话那条主链路，这里画侧栏切出来的三个整页。
//! 同样只读数据、只回动作，不碰后端。

use cpui::{Appearance, IconName, Style, Ui};

use crate::agentview;
use crate::backend::{ModelList, SessionRow};
use crate::configview::{self, ConfigSection};
use crate::entityview;
use crate::mcpview;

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
    /// 在指定工作区里新建会话（内核会按那个根重起）。
    NewInWorkspace(String),
    Switch(String),
    Rename(String),
    Delete(String),
}

/// 设置页的分栏。
///
/// 前十栏是拼装好的东西（运行期、模型、工具开关、子代理、提示词、MCP、CLI 设置、Skills、项目、诊断）；
/// 后面用 `Config(段名)` 覆盖 TUI 那 24 页里所有的纯配置页——每一栏就是把
/// `config.toml` 的一个段逐键铺开。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Runtime,
    Models,
    Tools,
    Prompt,
    Mcp,
    Clis,
    Skills,
    Projects,
    Diagnostics,
    /// 子代理：定义清单 + 增删改（写项目层 `.omnicrawl/agents`）。
    Agents,
    Config(&'static str),
    /// 结构化清单（模型库 / 渠道 / 向量 / 重排序 / 决策 / TTS）。
    Entities(&'static str),
}

impl SettingsTab {
    pub const BASE: [SettingsTab; 10] = [
        SettingsTab::Runtime,
        SettingsTab::Models,
        SettingsTab::Tools,
        SettingsTab::Agents,
        SettingsTab::Prompt,
        SettingsTab::Mcp,
        SettingsTab::Clis,
        SettingsTab::Skills,
        SettingsTab::Projects,
        SettingsTab::Diagnostics,
    ];

    pub fn label(self) -> String {
        match self {
            SettingsTab::Runtime => "运行期".to_string(),
            SettingsTab::Models => "模型".to_string(),
            SettingsTab::Tools => "工具".to_string(),
            SettingsTab::Agents => "子代理".to_string(),
            SettingsTab::Prompt => "提示词".to_string(),
            SettingsTab::Mcp => "MCP".to_string(),
            SettingsTab::Clis => "CLI 设置".to_string(),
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
            SettingsTab::Clis => "clis".to_string(),
            SettingsTab::Skills => "skills".to_string(),
            SettingsTab::Projects => "projects".to_string(),
            SettingsTab::Diagnostics => "diagnostics".to_string(),
            SettingsTab::Agents => "agents".to_string(),
            SettingsTab::Config(key) => format!("config:{key}"),
            SettingsTab::Entities(key) => format!("entities:{key}"),
        }
    }

    /// 解析 `--snapshot settings:<名字>`；认不出时返回 `None`。
    pub fn parse(name: &str) -> Option<SettingsTab> {
        if let Some(section) = name.strip_prefix("config:") {
            return configview::SECTIONS
                .iter()
                .find(|spec| spec.key == section)
                .map(|spec| SettingsTab::Config(spec.key));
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
    pub models: &'a ModelList,
    pub skills: &'a [(String, String)],
    /// CLI 注册表：(名称, 介绍)。
    pub clis: &'a [(String, String)],
    /// CLI 设置栏：已经点过一次「删」、等第二次确认的那一条。
    pub cli_pending: Option<&'a str>,
    pub projects: &'a [(String, String, bool)],
    pub tool_switches: &'a [(String, bool)],
    /// `[tools]` 读不出来的原因（空串表示没问题）。
    pub tool_error: &'a str,
    /// 提示词附加段的可变草稿（输入框直接改它）。
    pub prompt_append: &'a mut String,
    /// 装配好的 system prompt（只读投影，提示词页照原样显示）。
    pub system_prompt: &'a str,
    /// 模板实际落点（空串＝这份构建用的是编译期内嵌模板）。
    pub prompt_templates: &'a str,
    /// 「提示词管理」：最近用过的提问（正文, 「07-12 15:03」）。
    pub prompt_history: &'a [(String, String)],
    /// 那一栏的搜索词（输入框直接改）。
    pub prompt_query: &'a mut String,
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
    /// 上面那条错误属于哪一份清单；只在那份清单页显示。
    pub entity_error_pane: &'a str,
    /// 已经点过一次「删」、等第二次确认的那一条（清单键）。
    pub entity_pending: &'a mut Option<String>,
    /// 正在提交（按钮显示「保存中…」）。
    pub entity_busy: bool,
    /// 子代理栏：当前工作区可见的定义清单（还没读到时为 `None`）。
    pub agents: Option<&'a agentview::AgentCatalog>,
    /// 子代理栏：正在编辑的表单。
    pub agent_draft: &'a mut Option<agentview::Draft>,
    /// 子代理栏：上一次写失败的原因（成功时清空）。
    pub agent_error: &'a str,
    /// 子代理栏：写入在途。
    pub agent_busy: bool,
    /// 子代理栏：已经点过一次「删」、等第二次确认的那一条。
    pub agent_pending: &'a mut Option<String>,
    /// MCP 栏：全局设置与 Server 清单（还没读到时为 `None`）。
    pub mcp_settings: Option<&'a mcpview::McpSettings>,
    /// MCP 栏：配置读不出来的原因（空串表示没问题）。
    pub mcp_load_error: &'a str,
    /// MCP 栏：上一次保存成功的一句话回执。
    pub mcp_notice: &'a str,
    /// MCP 栏：正在编辑的 Server 表单。
    pub mcp_draft: &'a mut Option<mcpview::Draft>,
    /// MCP 栏：上一次保存失败的原因（成功时清空）。
    pub mcp_error: &'a str,
    /// MCP 栏：写入在途。
    pub mcp_busy: bool,
    /// MCP 栏：已经点过一次「删」、等第二次确认的那台 Server。
    pub mcp_pending: &'a mut Option<String>,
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
    ToggleTool {
        name: String,
        enabled: bool,
    },
    /// 保存提示词附加段。
    SavePrompt,
    /// CLI 设置栏：第一次点删除，进入待确认态。
    CliArmDelete(String),
    /// CLI 设置栏：第二次点删除，真正删掉这条登记。
    CliDelete(String),
    /// 提示词页：重读一遍装配好的 system prompt（切模式、改附加段之后用）。
    ReloadPrompt,
    /// 提示词管理：按当前搜索词重查历史提问。
    SearchPromptHistory,
    /// 提示词管理：把这一条历史提问填回输入框。
    UsePrompt(String),
    /// 配置栏：翻一个布尔值。
    ConfigToggle {
        section: &'static str,
        key: String,
        value: bool,
    },
    /// 配置栏：下拉 / 步进器直接把值写回（不走草稿，改一下就存）。
    ConfigValue {
        section: &'static str,
        key: String,
        value: String,
    },
    /// 配置栏：开始编辑一行（非布尔）。
    ConfigEdit {
        key: String,
        value: String,
    },
    /// 配置栏：提交编辑。
    ConfigSave,
    /// 配置栏：放弃编辑。
    ConfigCancel,
    /// 清单：重新读这份清单。
    EntityRefresh(&'static str),
    /// 清单：新开一张表单。
    EntityNew(&'static str),
    /// 清单：改某一条。
    EntityEdit {
        collection: &'static str,
        key: String,
    },
    /// 清单：提交表单。
    EntitySave,
    /// 清单：丢弃表单。
    EntityCancel,
    /// 清单：删某一条。
    EntityDelete {
        collection: &'static str,
        key: String,
    },
    /// 清单：第一次点删，只挂起等确认。
    EntityArmDelete {
        key: String,
    },
    /// 清单：把某一条设成当前。
    EntityActivate {
        collection: &'static str,
        key: String,
    },
    /// 子代理栏：重新读定义清单。
    AgentRefresh,
    /// 子代理栏：新开一张表单。
    AgentNew,
    /// 子代理栏：改某一条（把它的提示词等填进表单）。
    AgentEdit(String),
    /// 子代理栏：提交表单。
    AgentSave,
    /// 子代理栏：丢弃表单。
    AgentCancel,
    /// 子代理栏：第一次点删，只挂起等确认。
    AgentArmDelete(String),
    /// 子代理栏：删某一条。
    AgentDelete(String),
    /// MCP 栏：面板里点出来的动作（开关 / 新增 / 编辑 / 保存 / 删除 / 重读），
    /// 由 `app` 翻成后端命令或表单状态。
    Mcp(mcpview::Action),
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
    /// 把这一条子代理会话开成一格标签（同窗口多开，不再另起窗口）。
    Open {
        task: String,
        title: String,
    },
}

// ---------------------------------------------------------------- 单选行

/// 一个「选它」的圆点 + 一行可截断的标题，被点中时返回 `true`。
///
/// `radio` 自带的标签文字既不换行也不截断（长标题会顶到右边的时间与按钮上），所以
/// 圆点交给 `radio`、标题自己画一份能截断的；鼠标悬停能看到完整标题。
fn pick(ui: &mut Ui<'_>, current: &mut String, key: &str, title: &str, reserved: f32) -> bool {
    let changed = ui.radio(current, key.to_string(), "").changed();
    // 标题必须先定宽再截断：只挂 `truncate()` 的话，长标题（「修复以下问题 “…API_KEY…”」
    // 这类）会把整行撑宽，整列跟着变宽，页头的「刷新 / 新建」和每行右边的「删除」
    // 就被顶到窗口外——按钮看得见点不到，等于没有。
    let room = (ui.available_width() - reserved).max(60.0);
    ui.text(title).w(room).truncate().tooltip(title);
    changed
}

/// 单独标记加载中与发现失败，网关离线时本地模型仍可切换。
fn model_status(ui: &mut Ui<'_>, models: &ModelList) {
    if let Some(error) = &models.error {
        ui.text(error).w_fill().text_sm().truncate().tooltip(error);
    } else if models.loading {
        ui.text("正在读取网关模型…").text_sm().muted();
    } else if models.rows.is_empty() {
        ui.text("没有可用模型").text_sm().muted();
    }
}

/// 模型弹窗和设置页按同一选择串标记当前项，允许不同渠道使用相同的模型名。
pub fn model_picker(ui: &mut Ui<'_>, models: &ModelList) -> Option<String> {
    let mut chosen = None;
    // 对话框宽 512，滚动区需要明确的内容宽度。
    ui.container(Style::column().w(440.0).gap(6.0))
        .children(|ui| {
            model_status(ui, models);
            if models.rows.is_empty() {
                return;
            }
            ui.scroll()
                .style(Style::column().w(430.0).max_h(400.0).gap(2.0))
                .children(|ui| {
                    for (id, name, provider) in &models.rows {
                        let detail = if id.contains('/') || id == name {
                            provider.clone()
                        } else {
                            format!("{provider} · {id}")
                        };
                        if ui
                            .menu_item(name.as_str())
                            .description(detail)
                            .checked(id == &models.current)
                            .clicked()
                        {
                            chosen = Some(id.clone());
                        }
                    }
                });
        });
    chosen
}

/// 会话页：按工作区分组，最新用过的排在最前。
///
/// 组序直接照内核给的行序：`list_sessions` 按 `updated_at` 倒序，所以某个工作区第一次
/// 出现的那一刻就是它最近一次活动；组内也已经是新的在上。组头的「新建会话」把新会话
/// 落到那个工作区（内核按新根重起），不用先切工作区再新建。
pub fn sessions(
    ui: &mut Ui<'_>,
    rows: &[SessionRow],
    rename_draft: &mut String,
    pending_delete: Option<&str>,
) -> SessionsAction {
    let mut action = SessionsAction::None;
    // 会话可以很多（50 条上限 + 多个工作区）：这一页必须能滚，否则超出一屏的组既看不到
    // 也点不到。
    ui.scroll().fill().p(24).gap(12).children(|ui| {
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
        // 改名框不铺满整行：输入框拉满 1100px 只为了让「保存」留在最右边，读起来像
        // 一条没标题的表单。给它一个和「重命名当前会话」大致等长的宽度。
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let _ = ui
                .text_input(rename_draft)
                .placeholder("重命名当前会话")
                .w(320.0);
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
            return;
        }
        // 「哪一个是当前会话」是单选 → 用 `radio` 一组的原样，点一下就是切过去。
        // 原先是一个 `●/○` 字 + 一个「切换」按钮，同一个意思写了两遍。
        let mut current = rows
            .iter()
            .find(|row| row.current)
            .map(|row| row.id.clone())
            .unwrap_or_default();

        // 按工作区归拢（保持首次出现的先后＝最近活动先后），不重排会话本身。
        let groups = group_by_workspace(rows);

        for (index, (workspace, group)) in groups.iter().enumerate() {
            if index > 0 {
                ui.separator();
            }
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.text(workspace_label(workspace))
                    .text_size(13.0)
                    .font_semibold();
                // 同一个目录名可能不止一处：完整路径留在旁边，占掉剩下的宽度，放不下就
                // 省略（悬停看全文）。`w_fill` 会先给右边的「N 条会话」和按钮让位。
                ui.text(*workspace)
                    .truncate()
                    .w_fill()
                    .text_sm()
                    .muted()
                    .tooltip(*workspace);
                ui.text(format_args!("{} 条会话", group.len()))
                    .truncate()
                    .text_sm()
                    .muted();
                // 老记录可能没有工作区：那种组里别给「新建」（不知道该切到哪个根）。
                if !workspace.is_empty()
                    && ui.button("新建会话").small().icon(IconName::Plus).clicked()
                {
                    action = SessionsAction::NewInWorkspace((*workspace).to_string());
                }
            });
            for row in group {
                let confirming = pending_delete == Some(row.id.as_str());
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    // 右边那两截（时间 · 条数 + 删除）大约占 230px，再留 20px 给间距。
                    if pick(ui, &mut current, &row.id, &row.title, 250.0) {
                        action = SessionsAction::Switch(row.id.clone());
                    }
                    ui.spacer();
                    ui.text(format_args!("{} · {} 条", row.updated, row.messages))
                        .text_sm()
                        .muted();
                    // 删除要两下：先变成「确认删除」，再点才真删。
                    let label = if confirming { "确认删除" } else { "删除" };
                    let mut button = ui.button(label).small();
                    if confirming {
                        button = button.danger();
                    }
                    if button.clicked() {
                        action = SessionsAction::Delete(row.id.clone());
                    }
                });
            }
        }
    });
    action
}

/// 组头显示的工作区名：取最后一段目录名；根目录去掉结尾就空了，整段照显示。
fn workspace_label(path: &str) -> &str {
    if path.is_empty() {
        return "（未记录工作区）";
    }
    let trimmed = path.trim_end_matches(['\\', '/']);
    match trimmed.rsplit(['\\', '/']).next() {
        Some(name) if !name.is_empty() => name,
        _ => path,
    }
}

/// 按工作区归拢会话：组序照每组的首次出现（内核已按 `updated_at` 倒序，所以就是最近
/// 活动的工作区在前），组内顺序原样不动。
fn group_by_workspace(rows: &[SessionRow]) -> Vec<(&str, Vec<&SessionRow>)> {
    let mut groups: Vec<(&str, Vec<&SessionRow>)> = Vec::new();
    for row in rows {
        match groups
            .iter_mut()
            .find(|(workspace, _)| *workspace == row.workspace.as_str())
        {
            Some((_, group)) => group.push(row),
            None => groups.push((row.workspace.as_str(), vec![row])),
        }
    }
    groups
}

/// 推理强度的六档：取值与内核的 `VALID_REASONING_EFFORTS` 对齐（`none` 也算一档），
/// 文案与 TUI 设置页一致。原先这里只列到 `high`，`xhigh` / `max` 在界面上根本点不到。
pub(crate) const EFFORT_LEVELS: [(&str, &str); 6] = [
    ("none", "关闭"),
    ("low", "低"),
    ("medium", "中"),
    ("high", "高"),
    ("xhigh", "超高"),
    ("max", "最大"),
];

/// 把配置里的值折算到面板上的六档。
///
/// `disabled` / `off` 是 `none` 的别名，空串表示没配过（运行期也按 `none` 回显）；
/// 三者都落到「关闭」，否则 `toggle_group` 一个都不点亮，看着像控件坏了。
pub(crate) fn effort_level(raw: &str) -> &'static str {
    match omnicrawl_config::models::llm::normalize_reasoning_effort(raw) {
        Ok("low") => "low",
        Ok("medium") => "medium",
        Ok("high") => "high",
        Ok("xhigh") => "xhigh",
        Ok("max") => "max",
        _ => "none",
    }
}

/// 设置页：分栏，内容随分栏切换。
///
/// 取 `&mut SettingsData` 是因为「提示词」栏要直接编辑附加段草稿。
pub fn settings(ui: &mut Ui<'_>, data: &mut SettingsData<'_>) -> SettingsAction {
    let mut action = SettingsAction::None;
    // 这一页现在会很长（页签两行 + 下拉 + 表单），必须能滚：不滚动的话超出一屏的
    // 部分在 cpui 里既看不到也点不到。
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

        // 三组选择各用一件 cpui 组件：十栏与六份对象清单是页签（`Tabs`，选中底纹会滑
        // 过去、左右键可切），25 个配置段是下拉（`Combobox`，能打字筛）。原先这里是
        // 39 个 `button().primary()` 铺成四行，既是「按钮墙」，选中态也靠底色自己蹭。
        let mut picked = data.tab;
        let base: Vec<(SettingsTab, String)> = SettingsTab::BASE
            .iter()
            .map(|tab| (*tab, tab.label()))
            .collect();
        let base_bar = ui.tabs(&mut picked, &base).response();
        let collections: Vec<(SettingsTab, &str)> = entityview::COLLECTIONS
            .iter()
            .map(|(key, label)| (SettingsTab::Entities(key), *label))
            .collect();
        let collections_bar = ui.tabs(&mut picked, &collections).response();
        let mut section = data.tab;
        let sections: Vec<(SettingsTab, String)> = configview::SECTIONS
            .iter()
            .map(|spec| (SettingsTab::Config(spec.key), spec.label.to_string()))
            .collect();
        let combo = ui.row().w_fill().items_center().gap(8).children_with_response(|ui| {
            ui.text("配置段").text_sm().muted();
            let _ = ui
                .combobox(&mut section, &sections)
                .placeholder("选一段 config.toml")
                .small()
                .w(220.0);
        });
        // 排查「选完就切不动」：`OMNI_UI_TRACE` 打开时把这条链上的每个值都记一行。
        // 只在内容变的那一帧写：每帧一行会把日志按帧刷满，反而看不清点击落在哪一帧。
        {
            use std::sync::Mutex;
            static LAST: Mutex<String> = Mutex::new(String::new());
            let line = format!(
                "设置页 tab={} picked={} section={} 页签栏=({:.0},{:.0}) {:.0}×{:.0} 清单栏=({:.0},{:.0}) {:.0}×{:.0} 下拉=({:.0},{:.0})",
                data.tab.label(),
                picked.label(),
                section.label(),
                base_bar.rect().x,
                base_bar.rect().y,
                base_bar.rect().w,
                base_bar.rect().h,
                collections_bar.rect().x,
                collections_bar.rect().y,
                collections_bar.rect().w,
                collections_bar.rect().h,
                combo.1.rect().x,
                combo.1.rect().y,
            );
            if let Ok(mut last) = LAST.lock() {
                if *last != line {
                    *last = line.clone();
                    crate::log::trace(&line);
                }
            }
        }
        // 页签与下拉都只改本地副本，动作回到 `app` 之后才落到 `data.tab`：这样这一帧
        // 画出来的仍是旧栏的内容与旧栏的数据，不会出现「新标题 + 旧数据」的一帧。
        if picked != data.tab {
            action = SettingsAction::Tab(picked);
        } else if section != data.tab {
            action = SettingsAction::Tab(section);
        }
        ui.text(format_args!("当前模型：{}", data.model))
            .text_sm()
            .muted();
        // 外观跟「当前模型」一样属于全局设置，放在分栏内容之外，任何一栏都点得到。
        // 三选一用 `select`（cpui 自己的例子就是这么选外观的），比三个互斥按钮省地方，
        // 也不会让人误会「浅色」是个动作。
        ui.row().gap(8).items_center().children(|ui| {
            ui.text("外观").text_sm().muted();
            let mut appearance = data.appearance;
            let modes = [
                (Appearance::System, "跟随系统"),
                (Appearance::Light, "浅色"),
                (Appearance::Dark, "深色"),
            ];
            if ui.select(&mut appearance, &modes).small().changed() {
                action = SettingsAction::Appearance(appearance);
            }
            ui.text("跟随系统时，改 Windows 的浅色/深色这里会立刻跟着变；后两项固定住，只影响本次运行。")
                .text_sm()
                .muted();
        });
        ui.separator();

        match data.tab {
            SettingsTab::Runtime => {
                ui.text("审批模式").text_sm().muted();
                // 三选一、并排显示 → `toggle_group`（cpui 对「几个里选一个、要一直选着」
                // 的推荐控件）；按同一下会松开，松开就当没点，仍然停在原来的档。
                let mut approval = Some(data.approval.to_string());
                let changed = ui.toggle_group(&mut approval).small().children(|group| {
                    for mode in ["auto", "manual", "review"] {
                        group.item(mode.to_string(), mode);
                    }
                });
                if changed {
                    if let Some(mode) = approval {
                        if mode != data.approval {
                            action = SettingsAction::Approval(mode);
                        }
                    }
                }

                ui.text("推理强度").text_sm().muted();
                // 六档与内核一致：关闭 / 低 / 中 / 高 / 超高 / 最大。当前值先折算到其中一档，
                // 别名（`disabled`、空串）不会让整排一个都不点亮。
                let current = effort_level(data.effort);
                let mut effort = Some(current.to_string());
                let changed = ui.toggle_group(&mut effort).small().children(|group| {
                    for (value, label) in EFFORT_LEVELS {
                        group.item(value.to_string(), label);
                    }
                });
                if changed {
                    if let Some(level) = effort {
                        // 再点一下当前档会松开（`Option` 变 `None`），松开就当没点，仍停在原档。
                        if level != current {
                            action = SettingsAction::Effort(level);
                        }
                    }
                }
                ui.text("关闭 = 不要求推理；超高 / 最大是否生效，取决于模型与网关。")
                    .text_sm()
                    .muted();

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
                model_status(ui, data.models);
                let mut current = data.models.current.clone();
                for (id, name, provider) in &data.models.rows {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        if pick(ui, &mut current, id, name, 320.0) {
                            action = SettingsAction::SwitchModel(id.clone());
                        }
                        ui.spacer();
                        ui.text(provider.as_str()).w(90.0).text_sm().muted().truncate().tooltip(provider);
                        let model_id = id.strip_prefix(provider.as_str())
                            .and_then(|rest| rest.strip_prefix('/'))
                            .unwrap_or(id);
                        ui.text(model_id).w(180.0).mono().text_sm().muted().truncate().tooltip(id);
                    });
                    ui.separator();
                }
            }
            SettingsTab::Tools => {
                // 空表分两种：真没读到（配置里没有这一段）和读失败（段里有不认识的键）。
                // 后者必须把原因摆出来，否则「没有读到」会被当成「我明明写了」。
                let enabled = data.tool_switches.iter().filter(|(_, on)| *on).count();
                if !data.tool_switches.is_empty() {
                    ui.text(format_args!(
                        "工具开关（{} 开 / {} 关）。翻一下即时重建工具表，不影响已进行的回合。",
                        enabled,
                        data.tool_switches.len().saturating_sub(enabled)
                    ))
                    .text_sm()
                    .muted();
                } else if data.tool_error.is_empty() {
                    ui.empty("没有读到 [tools] 配置").icon(IconName::Settings);
                } else {
                    ui.empty("[tools] 配置读不出来")
                        .description(data.tool_error)
                        .icon(IconName::Settings);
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
                // System prompt：装配结果只读展示。模板 + 顾问准则 + 模式区块 + 附加段
                // 由后端合成，界面不重拼；要改的是下面那个附加段。
                ui.row().w_fill().items_center().children(|ui| {
                    ui.text("System prompt").text_sm();
                    ui.spacer();
                    if ui.button("重新读取").small().clicked() {
                        action = SettingsAction::ReloadPrompt;
                    }
                });
                ui.text(format_args!(
                    "当前 {} 字；由模板{} + 顾问准则 + 模式区块 + 下面的附加段合成，这里只读。",
                    data.system_prompt.chars().count(),
                    if data.prompt_templates.is_empty() {
                        "（编译期内嵌）".to_string()
                    } else {
                        format!("（{}）", data.prompt_templates)
                    }
                ))
                .text_sm()
                .muted();
                if data.system_prompt.is_empty() {
                    ui.text("还没有读到 system prompt").text_sm().muted();
                } else {
                    // 整段提示词是几万字：限高滚动，别把下面的附加段顶到屏幕外。
                    text_box(ui, data.system_prompt, 320.0);
                }
                ui.separator();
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
                ui.separator();
                // 提示词管理：历史提问的可搜索清单，选中一条就填回输入框接着改。
                ui.text("提示词管理").text_sm();
                ui.text("最近用过的提问，按时间倒序；点「填入」把这条放回输入框，跳回对话接着改。")
                    .text_sm()
                    .muted();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let width = (ui.available_width() - 110.0).max(160.0);
                    let _ = ui
                        .text_input(data.prompt_query)
                        .placeholder("按关键词过滤，留空＝全部")
                        .w(width);
                    if ui.button("搜索").small().clicked() {
                        action = SettingsAction::SearchPromptHistory;
                    }
                });
                if data.prompt_history.is_empty() {
                    ui.text("没有历史提问（还没问过，或搜索词没命中）")
                        .text_sm()
                        .muted();
                } else {
                    // 按条数给高：只有三条时留一大片空白看着像没画完；超过六条再滚动。
                    let list_h = (data.prompt_history.len() as f32 * 34.0 + 4.0).min(212.0);
                    ui.scroll().w_fill().h(list_h).gap(4).children(|ui| {
                        for (text, stamp) in data.prompt_history {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text(text.as_str()).text_sm().truncate();
                                ui.spacer();
                                ui.text(stamp.as_str()).text_sm().muted();
                                if ui.button("填入").small().clicked() {
                                    action = SettingsAction::UsePrompt(text.clone());
                                }
                            });
                        }
                    });
                }
            }
            SettingsTab::Mcp => {
                // 与 TUI 的 MCP 面板对映：全局开关、策略、默认超时与 Server 的增删改都在
                // 这一栏里直接做（保存即写盘并热重连）；连接状态只读，摆在最后。
                let pending = data.mcp_pending.clone();
                let pane = mcpview::PaneData {
                    settings: data.mcp_settings,
                    load_error: data.mcp_load_error,
                    notice: data.mcp_notice,
                    error: data.mcp_error,
                    busy: data.mcp_busy,
                    pending_delete: pending.as_deref(),
                };
                let picked = mcpview::pane(ui, &pane, data.mcp_draft.as_mut());
                if !matches!(picked, mcpview::Action::None) {
                    action = SettingsAction::Mcp(picked);
                }
                ui.separator();
                ui.text("MCP 状态").text_sm().muted();
                if data.mcp.is_empty() {
                    ui.empty("还没有读到 MCP 状态").icon(IconName::PanelRight);
                }
                text_box(ui, data.mcp, 380.0);
            }
            SettingsTab::Clis => {
                ui.text(format_args!("已登记 {} 个 CLI", data.clis.len()))
                    .text_sm()
                    .muted();
                ui.text("CLI 注册表保存在 ~/.OmniCrawl/cli_registry.toml；模型使用 CLI 后可通过 config_edit 登记，登记表随 Skill 列表一起发给 Agent。")
                    .text_sm()
                    .muted();
                if data.clis.is_empty() {
                    ui.empty("还没有登记 CLI").icon(IconName::Sparkle);
                }
                for (name, detail) in data.clis {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.text(name.as_str()).text_sm().font_bold();
                        ui.spacer();
                        let armed = data.cli_pending == Some(name.as_str());
                        if ui
                            .button(if armed { "确认删除" } else { "删除" })
                            .small()
                            .clicked()
                        {
                            action = if armed {
                                SettingsAction::CliDelete(name.clone())
                            } else {
                                SettingsAction::CliArmDelete(name.clone())
                            };
                        }
                    });
                    if detail.is_empty() {
                        ui.text("（暂无介绍）").text_sm().muted();
                    } else {
                        ui.text(detail.as_str()).text_sm().muted();
                    }
                    ui.separator();
                }
            }
            SettingsTab::Skills => {
                ui.text(format_args!("已装载 {} 个 Skill", data.skills.len()))
                    .text_sm()
                    .muted();
                // 这一栏只是清单。真正能改的两处都在配置段里，把路指清楚，免得再
                // 把「建议 Skill」开关当成 Skill 管理。
                ui.text("常驻 Skill 与额外路径在「配置段 → Skills 管理」；「建议 Skill」开关在「提问建议」段。")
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
                let mut current = data
                    .projects
                    .iter()
                    .find(|project| project.2)
                    .map(|project| project.1.clone())
                    .unwrap_or_default();
                for (name, path, _) in data.projects {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        if pick(ui, &mut current, path, name, 340.0) {
                            action = SettingsAction::SwitchWorkspace(path.clone());
                        }
                        ui.spacer();
                        // 路径一律按定宽截断：仓库路径能长到把「重新读取」顶出窗口。
                        ui.text(path.as_str())
                            .w(320.0)
                            .mono()
                            .text_sm()
                            .muted()
                            .truncate();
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

                // 系统集成：托盘、开机自启。两者都读真实系统状态（托盘线程的状态位、
                // 注册表），不是本实例自己的记忆。本地决策服务是部署状态而不是诊断，
                // 已经挪到「决策」页（见 `decision_service`）。
                ui.text("系统集成").text_sm().muted();
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    ui.text("系统托盘").text_sm();
                    ui.spacer();
                    ui.text(data.tray).text_sm().muted();
                });
                // 开机自启是「一个布尔状态」→ `switch`，别再拿一个「开启/取消」按钮去
                // 表示：按钮只说得清动作，说不清现在是什么状态。
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    let mut on = data.autostart;
                    if ui.switch(&mut on, "开机自启").changed() {
                        action = SettingsAction::ToggleAutostart;
                    }
                    ui.text(if data.autostart {
                        "已登记（自启时 --minimized 直接进托盘）"
                    } else {
                        "未登记"
                    })
                    .text_sm()
                    .muted();
                });
                ui.text("本地决策服务的权重与自部署在「决策」页。")
                    .text_sm()
                    .muted();
            }
            SettingsTab::Agents => {
                match data.agents {
                    Some(catalog) => {
                        let pending = data.agent_pending.clone();
                        let picked = agentview::pane(
                            ui,
                            catalog,
                            data.agent_draft.as_mut(),
                            data.agent_error,
                            data.agent_busy,
                            pending.as_deref(),
                        );
                        match picked {
                            agentview::Action::None => {}
                            agentview::Action::Refresh => action = SettingsAction::AgentRefresh,
                            agentview::Action::New => action = SettingsAction::AgentNew,
                            agentview::Action::Edit(name) => {
                                action = SettingsAction::AgentEdit(name)
                            }
                            agentview::Action::Save => action = SettingsAction::AgentSave,
                            agentview::Action::Cancel => action = SettingsAction::AgentCancel,
                            agentview::Action::ArmDelete(name) => {
                                action = SettingsAction::AgentArmDelete(name)
                            }
                            agentview::Action::Delete(name) => {
                                action = SettingsAction::AgentDelete(name)
                            }
                        }
                    }
                    None => {
                        ui.text("还没有读到子代理清单").text_sm().muted();
                        if ui.button("读取").small().clicked() {
                            action = SettingsAction::AgentRefresh;
                        }
                    }
                }
            }
            SettingsTab::Config(section) => {
                // 只接一手 `config_pane` 的动作，不能直接赋值：上面页签栏与配置段下拉
                // 刚发出的 `Tab(..)` 就在 `action` 里，而配置栏绝大多数帧都返回 `None`，
                // 一赋值就把切栏的请求抹掉了——「选了配置段就再也切不出去」正是这么来的。
                let pane = config_pane(ui, section, data);
                if !matches!(pane, SettingsAction::None) {
                    action = pane;
                }
            }
            SettingsTab::Entities(collection) => {
                // 「决策」页先铺这台机器上的决策服务现状与两个准备动作，再铺决策模型清单：
                // 权重、自部署是部署状态，和清单里那几行模型配置不是一类东西。
                if collection == "decisions" {
                    decision_service(ui, data, &mut action);
                    ui.separator();
                }
                match data.entities.iter().find(|item| item.collection == collection) {
                    Some(pane) => {
                        let pending = data.entity_pending.clone();
                        // 报错只跟着它自己那份清单走：切到别的清单时，上一份的错
                        // 不能挂在新的清单标题下面。
                        let error = if data.entity_error_pane == collection {
                            data.entity_error
                        } else {
                            ""
                        };
                        let picked = entityview::pane(
                            ui,
                            pane,
                            data.entity_draft.as_mut(),
                            error,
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

/// 「决策」页顶部的本地决策服务：现状一行、权重下载、一键拉起外部服务。
///
/// 原来挂在「诊断 → 系统集成」里，跟托盘、开机自启挤在一起。它读的是进程与磁盘
/// （服务有没有在跑、权重下没下完），不是「诊断信息」，摆到「决策」页才跟决策模型
/// 清单挨着。
fn decision_service(ui: &mut Ui<'_>, data: &SettingsData<'_>, action: &mut SettingsAction) {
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
                    *action = SettingsAction::FetchModel;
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
            *action = SettingsAction::RunBoot;
        }
        ui.text("决策接口 / 抓取接口 / OneJev 自部署：已在跑就复用，不会起第二份")
            .text_sm()
            .muted();
    });
}

/// 一块等宽的只读文本：高度封顶，超出在框里滚。
///
/// 原来是 `max_h`（只是「最高不超过」）：文本照样整体排出来，多出来的部分溢出到框外，
/// 而页面滚动区按框高算总高——溢出那段既看不见、也滚不到，MCP 页那份工具清单的尾巴
/// 就是这么丢的。现在按行数算一个不超过 `max_h` 的固定高度，里面套滚动区：
/// 短文本框就矮，长文本在框内上下滑。
fn text_box(ui: &mut Ui<'_>, text: &str, max_h: f32) {
    let theme = ui.theme();
    // 12px 等宽小字：一行 18.5px（含行距），上内边距 10px 之后第一行字顶还要再低 3px，
    // 下内边距 10px。
    const LINE: f32 = 18.5;
    const LEAD: f32 = 13.0;
    let lines = text.lines().count().max(1) as f32;
    let wanted = lines * LINE + 20.0;
    // 封顶高度对到整行、并正好切在行与行之间：差几像素时最后一行会露出半截字，
    // 看着像被裁了。把「首行落点 + 整行数」算准，滚动区底边就不会啃字。
    let height = if wanted <= max_h {
        wanted
    } else {
        let rows = ((max_h - 20.0 - LEAD) / LINE).floor().max(1.0);
        20.0 + LEAD + rows * LINE
    };
    ui.scroll()
        .w_fill()
        .h(height)
        .p(10)
        .gap(2)
        .bg(theme.muted)
        .rounded(theme.radius_sm)
        .children(|ui| {
            ui.text(text).mono().text_sm();
        });
}

/// 配置栏：把 `config.toml` 的一个段按「中文名 + 一句说明 + 合适的控件」铺开。
///
/// 文案与控件来自 [`configview`] 的字段表：布尔给开关、枚举给下拉、数字给步进器、
/// 凭据只显示「已配置 / 未配置」。字段表没收录的键仍按原始键铺在「其他设置」里，
/// 不会因为界面改版而丢掉可改性。
fn config_pane(
    ui: &mut Ui<'_>,
    section: &'static str,
    data: &mut SettingsData<'_>,
) -> SettingsAction {
    let mut action = SettingsAction::None;
    let spec = configview::section_spec(section);
    let rows = configview::section(data.config, section)
        .map(|found| found.rows.as_slice())
        .unwrap_or(&[]);
    // 先按共享借用取说明文本，再把 `config_edit` 的独占借用拿出来给闭包用。
    // 沙盒那行「当前实际能力」只属于沙盒：`config_note` 是实例级字段，切到别的段
    // 不清掉就会把沙盒说明挂到模型参数、工具开关头上。
    let note = if section == "sandbox" {
        data.config_note
    } else {
        configview::section_note(section)
    };
    let edit = &mut *data.config_edit;

    if !note.is_empty() {
        ui.text(note).text_sm().muted();
    }
    // `[skills]` 整段缺席也是常态（模板里全是注释）：那一段仍按空值把字段画出来。
    if rows.is_empty() && !configview::renders_missing_keys(section) {
        ui.empty("这一段还没有配置").icon(IconName::Settings);
        return action;
    }

    // 三类行各有去处：字段表收录的按字段画；MCP 的服务器按名字归组；剩下的原始键兜底。
    let mut servers: Vec<&configview::ConfigRow> = Vec::new();
    let mut rest: Vec<&configview::ConfigRow> = Vec::new();
    let mut hidden = false;
    for row in rows {
        if configview::elsewhere(section, &row.key) {
            hidden = true;
            continue;
        }
        if section == "mcp" && row.key.starts_with("servers.") {
            servers.push(row);
            continue;
        }
        if configview::field(section, &row.key).is_none() {
            rest.push(row);
        }
    }

    ui.form().children(|ui| {
        if let Some(spec) = spec {
            for field in spec.fields {
                if let Some(row) = rows.iter().find(|row| row.key == field.key) {
                    setting_row(ui, section, field, &row.key, row, edit, &mut action);
                } else if configview::renders_missing_keys(section)
                    && (section != "approval" || field.key == "codex_auto_review")
                {
                    // 配置里整条缺席也照画：留空＝默认值，用户才知道该在哪儿填。
                    let blank = configview::blank_row(field);
                    setting_row(ui, section, field, field.key, &blank, edit, &mut action);
                }
            }
            if hidden && !spec.elsewhere.is_empty() {
                ui.text(spec.elsewhere).text_sm().muted();
            }
        }
        if !servers.is_empty() {
            mcp_servers(ui, &servers, edit, &mut action);
        }
        if !rest.is_empty() {
            ui.separator();
            ui.text("其他设置（原文键名）")
                .text_sm()
                .font_semibold()
                .muted();
            for row in &rest {
                raw_row(ui, section, row, edit, &mut action);
            }
        }
    });
    action
}

/// 一个设置项：左边中文名 + 说明，右边控件。
fn setting_row(
    ui: &mut Ui<'_>,
    section: &'static str,
    field: &configview::Field,
    full_key: &str,
    row: &configview::ConfigRow,
    edit: &mut Option<(String, String)>,
    action: &mut SettingsAction,
) {
    let hint = (!field.hint.is_empty()).then_some(field.hint);
    ui.field(field.label)
        .when_some(hint, |field, hint| field.description(hint))
        .children(|ui| match &field.control {
            configview::Control::Switch => {
                // 拨到哪边就是哪边的值：比「开 / 关」两枚按钮少猜一次当前状态。
                let mut on = row.value == "开";
                if ui.switch(&mut on, "").changed() {
                    *action = SettingsAction::ConfigToggle {
                        section,
                        key: full_key.to_string(),
                        value: on,
                    };
                }
            }
            configview::Control::Choice(options) => {
                let options: Vec<(&str, &str)> = options
                    .iter()
                    .map(|(value, label)| (*value, *label))
                    .collect();
                let mut current = row.value.as_str();
                if ui.select(&mut current, &options).small().w(260.0).changed() {
                    *action = SettingsAction::ConfigValue {
                        section,
                        key: full_key.to_string(),
                        value: current.to_string(),
                    };
                }
                // 别名（`ask` 之于 `manual`）不在下拉里：把现值说出来，选一项就归一化了。
                if !options.iter().any(|(value, _)| *value == current) && !row.value.is_empty() {
                    ui.text(format_args!("当前：{}", row.value))
                        .text_sm()
                        .muted();
                }
            }
            configview::Control::Int {
                min,
                max,
                step,
                unit,
            } => {
                if let Ok(mut number) = row.value.parse::<i64>() {
                    ui.row().items_center().gap(6).children(|ui| {
                        if ui
                            .number_input(&mut number, *min..=*max)
                            .step(*step)
                            .small()
                            .w(140.0)
                            .changed()
                        {
                            *action = SettingsAction::ConfigValue {
                                section,
                                key: full_key.to_string(),
                                value: number.to_string(),
                            };
                        }
                        if !unit.is_empty() {
                            ui.text(*unit).text_sm().muted();
                        }
                    });
                } else {
                    // 值读不成整数（空串、手写坏的值）：退回文本编辑，别把原值吞掉。
                    edit_value(ui, full_key, &row.value, "输入数字", edit, action);
                }
            }
            configview::Control::Float {
                min,
                max,
                step,
                decimals,
                unit,
            } => {
                if let Ok(mut number) = row.value.parse::<f64>() {
                    ui.row().items_center().gap(6).children(|ui| {
                        if ui
                            .number_input(&mut number, *min..=*max)
                            .step(*step)
                            .decimals(*decimals)
                            .small()
                            .w(140.0)
                            .changed()
                        {
                            *action = SettingsAction::ConfigValue {
                                section,
                                key: full_key.to_string(),
                                value: number.to_string(),
                            };
                        }
                        if !unit.is_empty() {
                            ui.text(*unit).text_sm().muted();
                        }
                    });
                } else {
                    edit_value(ui, full_key, &row.value, "输入数字", edit, action);
                }
            }
            configview::Control::Text { placeholder }
            | configview::Control::List { placeholder } => {
                edit_value(ui, full_key, &row.value, placeholder, edit, action);
            }
            configview::Control::Secret => {
                secret_row(ui, full_key, &row.value, edit, action);
            }
            configview::Control::ReadOnly => {
                ui.text(if row.value.is_empty() {
                    "（空）"
                } else {
                    row.value.as_str()
                })
                .text_sm()
                .muted()
                .truncate()
                .w(320.0);
            }
            configview::Control::Fixed(text) => {
                ui.text(*text).text_sm().muted();
            }
        });
}

/// 文本 / 列表 / 数字兜底：平时的样子是一行值 + 「修改」；点了才在这一行里出输入框。
fn edit_value(
    ui: &mut Ui<'_>,
    full_key: &str,
    value: &str,
    placeholder: &str,
    edit: &mut Option<(String, String)>,
    action: &mut SettingsAction,
) {
    let theme = ui.theme();
    let editing = edit.as_ref().is_some_and(|(key, _)| key == full_key);
    if editing {
        if let Some((_, draft)) = edit.as_mut() {
            ui.row().items_center().gap(6).children(|ui| {
                let _ = ui
                    .text_input(draft)
                    .small()
                    .w(300.0)
                    .placeholder(placeholder);
                if ui.key_pressed(cpui::Key::Enter) || ui.button("保存").small().primary().clicked()
                {
                    *action = SettingsAction::ConfigSave;
                }
                if ui.button("取消").small().clicked() {
                    *action = SettingsAction::ConfigCancel;
                }
            });
        }
    } else {
        ui.row().items_center().gap(8).children(|ui| {
            ui.text(if value.is_empty() { "（空）" } else { value })
                .text_sm()
                .text_color(if value.is_empty() {
                    theme.muted_foreground
                } else {
                    theme.foreground
                })
                .truncate()
                .w(280.0)
                .tooltip(value);
            if ui.button("修改").small().clicked() {
                *action = SettingsAction::ConfigEdit {
                    key: full_key.to_string(),
                    value: value.to_string(),
                };
            }
        });
    }
}

/// 凭据行：只说「已配置 / 未配置」，从不在界面上回显 Key。
fn secret_row(
    ui: &mut Ui<'_>,
    full_key: &str,
    value: &str,
    edit: &mut Option<(String, String)>,
    action: &mut SettingsAction,
) {
    let editing = edit.as_ref().is_some_and(|(key, _)| key == full_key);
    if editing {
        // 草稿从空串起：留空点取消就是「不改」，保存按钮也只在有内容时出现。
        if let Some((_, draft)) = edit.as_mut() {
            let can_save = !draft.trim().is_empty();
            ui.row().items_center().gap(6).children(|ui| {
                let _ = ui
                    .text_input(draft)
                    .small()
                    .w(300.0)
                    .placeholder("输入新的 Key")
                    .password()
                    .revealable();
                if can_save
                    && (ui.key_pressed(cpui::Key::Enter)
                        || ui.button("保存").small().primary().clicked())
                {
                    *action = SettingsAction::ConfigSave;
                }
                if ui.button("取消").small().clicked() {
                    *action = SettingsAction::ConfigCancel;
                }
            });
        }
    } else {
        let configured = value == "******";
        ui.row().items_center().gap(8).children(|ui| {
            ui.text(if configured { "已配置" } else { "未配置" })
                .text_sm()
                .muted();
            if ui
                .button(if configured { "更换" } else { "填写" })
                .small()
                .clicked()
            {
                *action = SettingsAction::ConfigEdit {
                    key: full_key.to_string(),
                    value: String::new(),
                };
            }
        });
    }
}

/// MCP 段的服务器：一台一段，开关与地址各自成行。
fn mcp_servers(
    ui: &mut Ui<'_>,
    rows: &[&configview::ConfigRow],
    edit: &mut Option<(String, String)>,
    action: &mut SettingsAction,
) {
    let mut names: Vec<&str> = Vec::new();
    for row in rows {
        let Some(rest) = row.key.strip_prefix("servers.") else {
            continue;
        };
        let Some((name, _)) = rest.split_once('.') else {
            continue;
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    for name in names {
        ui.separator();
        ui.text(format_args!("服务器 · {name}"))
            .text_size(13.0)
            .font_semibold();
        for field in configview::mcp_server_fields() {
            let full = format!("servers.{name}.{}", field.key);
            let Some(row) = rows.iter().find(|row| row.key == full) else {
                continue;
            };
            setting_row(ui, "mcp", field, &full, row, edit, action);
        }
        // 环境变量与请求头是任意键值表：留在 config.toml 里改，这里只说有几项。
        for (tail, label) in [("env", "环境变量"), ("headers", "请求头")] {
            let full = format!("servers.{name}.{tail}");
            if let Some(row) = rows.iter().find(|row| row.key == full) {
                ui.text(format_args!(
                    "{label}：{}（在 config.toml 维护）",
                    row.value
                ))
                .text_sm()
                .muted();
            }
        }
    }
}

/// 字段表没收录的键：中文名只能给键名，但开关 / 文本仍然按值类型给对。
fn raw_row(
    ui: &mut Ui<'_>,
    section: &'static str,
    row: &configview::ConfigRow,
    edit: &mut Option<(String, String)>,
    action: &mut SettingsAction,
) {
    let label = row.key.as_str();
    ui.field(label)
        .description("未收录中文说明的配置项")
        .children(|ui| match row.kind.as_str() {
            "bool" => {
                let mut on = row.value == "开";
                if ui.switch(&mut on, "").changed() {
                    *action = SettingsAction::ConfigToggle {
                        section,
                        key: row.key.clone(),
                        value: on,
                    };
                }
            }
            "table" => {
                ui.text(format_args!("{}（表）", row.value))
                    .text_sm()
                    .muted();
            }
            // 没收录的键也可能装的是凭据：照样只报「有没有」，不回显星号以外的值。
            _ if row.secret => secret_row(ui, &row.key, &row.value, edit, action),
            _ => edit_value(ui, &row.key, &row.value, "新值", edit, action),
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
                // 子代理的会话开成一格标签：和主会话并排，不再另起一个窗口。
                if *cancellable
                    && ui
                        .button("查看会话")
                        .small()
                        .ghost()
                        .icon(IconName::MessageSquare)
                        .clicked()
                {
                    action = TasksAction::Open {
                        task: id.clone(),
                        title: title.clone(),
                    };
                }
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

#[cfg(test)]
mod tests {
    use super::effort_level;
    use crate::configview;

    #[test]
    fn suggestion_and_skills_sections_do_not_share_a_label() {
        // `[suggestion]` 里只有一个叫 `skills` 的开关，`[skills]` 才是 Skill 自己的配置。
        // 两段各用各的名字：曾经 suggestion 挂着「skills 管理」，点开只有一个建议开关。
        assert_eq!(configview::section_label("suggestion"), "提问建议");
        assert_eq!(configview::section_label("skills"), "Skills 管理");
        assert!(!configview::section_note("suggestion").is_empty());
        assert!(!configview::section_note("skills").is_empty());
    }

    #[test]
    fn optional_switches_default_to_off_for_old_config() {
        for (section, key) in [("approval", "codex_auto_review"), ("memory_embedding", "enabled"), ("memory_rerank", "enabled")] {
            assert!(configview::renders_missing_keys(section));
            let row = configview::blank_row(configview::field(section, key).unwrap());
            assert_eq!(row.kind, "bool");
            assert_eq!(row.value, "关");
        }
    }

    #[test]
    fn every_config_section_key_is_listed_once() {
        let mut keys: Vec<&str> = configview::SECTIONS.iter().map(|spec| spec.key).collect();
        let total = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), total, "配置段下拉里不该有重复键");
    }

    #[test]
    fn every_field_key_is_defined_once_per_section() {
        // 同一段里重复写一个键，界面上就会出现两个控件抢同一个值。
        for spec in configview::SECTIONS {
            let mut keys: Vec<&str> = spec.fields.iter().map(|field| field.key).collect();
            let total = keys.len();
            keys.sort_unstable();
            keys.dedup();
            assert_eq!(keys.len(), total, "段 {} 里有重复字段", spec.key);
        }
        let mut keys: Vec<&str> = configview::mcp_server_fields()
            .iter()
            .map(|field| field.key)
            .collect();
        let total = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), total, "MCP 服务器字段里有重复键");
    }

    #[test]
    fn config_fields_are_found_by_their_dotted_key() {
        // 键是点分路径，字段表也按点分路径收录；写错了就会整段落进「其他设置」。
        assert_eq!(
            configview::field("llm", "defaults.reasoning_effort").map(|field| field.label),
            Some("默认推理强度")
        );
        assert_eq!(
            configview::field("mcp", "policy.require_confirmation_for_write").map(|f| f.label),
            Some("写操作需确认")
        );
        assert!(configview::field("llm", "no_such_key").is_none());
        assert!(configview::field("no_such_section", "enabled").is_none());
    }

    #[test]
    fn llm_profiles_point_at_the_channels_tab() {
        // 渠道地址与 Key 在「渠道」栏维护：这里只指路，不再铺一遍。
        assert!(configview::elsewhere("llm", "profiles.my-channel.api_key"));
        assert!(!configview::elsewhere(
            "llm",
            "defaults.request_timeout_seconds"
        ));
        assert!(!configview::elsewhere("mcp", "servers.aoci.enabled"));
    }

    #[test]
    fn effort_levels_cover_all_six_and_fold_aliases() {
        // 六档原样通过，别名（大小写 / 连字符 / disabled / 空串）折到对应档，
        // 认不出的落到「关闭」——否则设置面板一个档位都点不亮。
        assert_eq!(effort_level("low"), "low");
        assert_eq!(effort_level(" Medium "), "medium");
        assert_eq!(effort_level("high"), "high");
        assert_eq!(effort_level("xhigh"), "xhigh");
        assert_eq!(effort_level("X-High"), "xhigh");
        assert_eq!(effort_level("max"), "max");
        assert_eq!(effort_level("maximum"), "max");
        assert_eq!(effort_level("disabled"), "none");
        assert_eq!(effort_level(""), "none");
        assert_eq!(effort_level("ultra"), "none");
    }

    fn row(id: &str, workspace: &str, current: bool) -> super::SessionRow {
        super::SessionRow {
            id: id.to_string(),
            title: id.to_string(),
            updated: "12-01 09:30".to_string(),
            messages: 1,
            workspace: workspace.to_string(),
            current,
        }
    }

    #[test]
    fn sessions_group_by_workspace_in_first_seen_order() {
        // 行序来自内核（`updated_at` 倒序）：第一次出现的工作区就是最近用过的那一个，
        // 组序照它走；组内仍保持新的在上，不去动行序。
        let rows = vec![
            row("a", "D:\\code\\one", true),
            row("b", "D:\\code\\two", false),
            row("c", "D:\\code\\one", false),
        ];
        let groups = super::group_by_workspace(&rows);
        let order: Vec<(&str, Vec<&str>)> = groups
            .iter()
            .map(|(workspace, group)| {
                (
                    *workspace,
                    group.iter().map(|row| row.id.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            order,
            vec![
                ("D:\\code\\one", vec!["a", "c"]),
                ("D:\\code\\two", vec!["b"]),
            ]
        );
    }

    #[test]
    fn workspace_label_is_the_last_segment() {
        assert_eq!(super::workspace_label("D:\\code\\one"), "one");
        assert_eq!(super::workspace_label("/home/me/proj/"), "proj");
        // 根目录没有最后一段，整段照显示；空串给一句人话，别留一个空白的组头。
        assert_eq!(super::workspace_label("D:\\"), "D:");
        assert_eq!(super::workspace_label("/"), "/");
        assert_eq!(super::workspace_label(""), "（未记录工作区）");
    }
}
