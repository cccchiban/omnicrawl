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
    /// `[tools]` 读不出来的原因（空串表示没问题）。
    pub tool_error: &'a str,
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
    ToggleTool {
        name: String,
        enabled: bool,
    },
    /// 保存提示词附加段。
    SavePrompt,
    /// 配置栏：翻一个布尔值。
    ConfigToggle {
        section: &'static str,
        key: String,
        value: bool,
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

/// 会话页：列表 + 新建 + 重命名 + 删除（删除要连按两次）。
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

/// `/model` 的清单：所有渠道的模型按渠道分组铺开，点一条就切过去。
///
/// 与设置页「模型」栏的区别只在容器：那边是整页翻着看配置，这里是弹层里就地换一个接着干，
/// 所以一屏要尽量多的行——渠道名只在换组时画一次，行内只留圆点 + 模型名 + id。
/// 返回被点中的模型 id。
pub fn model_picker(
    ui: &mut Ui<'_>,
    rows: &[(String, String, String)],
    current: &str,
) -> Option<String> {
    let mut chosen = None;
    // 宽度必须定死：cpui 的对话框是 512，而滚动区里的 `available_width` 不是可视宽度
    // （按它排的列会被推到框外看不见），所以这里给容器一个确定的宽度。
    ui.container(Style::column().w(440.0).gap(6.0))
        .children(|ui| {
            if rows.is_empty() {
                ui.text("正在读取模型目录…").text_sm().muted();
                return;
            }
            let mut providers: Vec<&str> = rows.iter().map(|row| row.2.as_str()).collect();
            providers.sort_unstable();
            providers.dedup();
            ui.text(format_args!(
                "{} 个模型 · {} 个渠道 · 点一条直接切换",
                rows.len(),
                providers.len()
            ))
            .text_sm()
            .muted();
            // 渠道优先、模型名其次：同一个渠道下的模型挨在一起，找起来不用来回扫。
            let mut sorted: Vec<&(String, String, String)> = rows.iter().collect();
            sorted.sort_by(|left, right| {
                (left.2.as_str(), left.0.as_str()).cmp(&(right.2.as_str(), right.0.as_str()))
            });
            // 一行一条：名字 + 下面一行「渠道 · 模型 id」，当前那个打勾；整行可点。
            // 渠道多的机器（十几家）一屏装不下，清单自己滚，最高 400。
            ui.scroll()
                .style(Style::column().w(430.0).max_h(400.0).gap(2.0))
                .children(|ui| {
                    for (id, name, provider) in sorted {
                        if ui
                            .menu_item(name.as_str())
                            .description(format_args!("{provider} · {id}"))
                            .checked(id == current)
                            .clicked()
                        {
                            chosen = Some(id.clone());
                        }
                    }
                });
        });
    chosen
}

pub fn sessions(
    ui: &mut Ui<'_>,
    rows: &[(String, String, String, u64, bool)],
    rename_draft: &mut String,
    pending_delete: Option<&str>,
) -> SessionsAction {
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
        }
        // 「哪一个是当前会话」是单选 → 用 `radio` 一组的原样，点一下就是切过去。
        // 原先是一个 `●/○` 字 + 一个「切换」按钮，同一个意思写了两遍。
        let mut current = rows
            .iter()
            .find(|row| row.4)
            .map(|row| row.0.clone())
            .unwrap_or_default();
        for (id, title, updated, messages, _) in rows {
            let confirming = pending_delete == Some(id.as_str());
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                // 右边那两截（时间 · 条数 + 删除）大约占 230px，再留 20px 给间距。
                if pick(ui, &mut current, id, title, 250.0) {
                    action = SessionsAction::Switch(id.clone());
                }
                ui.spacer();
                ui.text(format_args!("{updated} · {messages} 条"))
                    .text_sm()
                    .muted();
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

/// 推理强度的六档：取值与内核的 `VALID_REASONING_EFFORTS` 对齐（`none` 也算一档），
/// 文案与 TUI 设置页一致。原先这里只列到 `high`，`xhigh` / `max` 在界面上根本点不到。
const EFFORT_LEVELS: [(&str, &str); 6] = [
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
fn effort_level(raw: &str) -> &'static str {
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

        // 三组选择各用一件 cpui 组件：八栏与六份对象清单是页签（`Tabs`，选中底纹会滑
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
            .map(|(key, label)| (SettingsTab::Config(key), (*label).to_string()))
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
                ui.text("点「切换」换模型：同网关下的模型沿用当前端点，配置过渠道的走渠道凭据。")
                    .text_sm()
                    .muted();
                if data.models.is_empty() {
                    ui.empty("没有读到模型目录").icon(IconName::Sparkle);
                }
                let mut sorted: Vec<&(String, String, String)> = data.models.iter().collect();
                sorted.sort_by(|left, right| left.0.cmp(&right.0));
                // 「当前模型」同样是单选：radio 顶掉 `●/○` + 「切换」两件套。
                let mut current = data.model.to_string();
                for (id, name, provider) in sorted {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        if pick(ui, &mut current, id, name, 320.0) {
                            action = SettingsAction::SwitchModel(id.clone());
                        }
                        ui.spacer();
                        ui.text(provider.as_str()).text_sm().muted();
                        // 同样要定宽：模型 id 有的很长，撑出去会把整列顶宽。
                        ui.text(id.as_str()).w(180.0).mono().text_sm().muted().truncate();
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

                // 系统集成：托盘、开机自启、本地决策服务。三者都读真实系统状态
                // （托盘线程的状态位、注册表、进程与磁盘），不是本实例自己的记忆。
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
                // 只接一手 `config_pane` 的动作，不能直接赋值：上面页签栏与配置段下拉
                // 刚发出的 `Tab(..)` 就在 `action` 里，而配置栏绝大多数帧都返回 `None`，
                // 一赋值就把切栏的请求抹掉了——「选了配置段就再也切不出去」正是这么来的。
                let pane = config_pane(ui, section, data);
                if !matches!(pane, SettingsAction::None) {
                    action = pane;
                }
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

/// 一块等宽的只读文本：高度封顶，超出在框里滚。
///
/// 原来是 `max_h`（只是「最高不超过」）：文本照样整体排出来，多出来的部分溢出到框外，
/// 而页面滚动区按框高算总高——溢出那段既看不见、也滚不到，MCP 页那份工具清单的尾巴
/// 就是这么丢的。现在按行数算一个不超过 `max_h` 的固定高度，里面套滚动区：
/// 短文本框就矮，长文本在框内上下滑。
fn text_box(ui: &mut Ui<'_>, text: &str, max_h: f32) {
    let theme = ui.theme();
    // 12px 等宽小字一行约 18.5px（含行距），上下内边距合计 20px。
    let lines = text.lines().count().max(1) as f32;
    let height = (lines * 18.5 + 20.0).min(max_h);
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

/// 配置栏：把 `config.toml` 的一个段逐键铺开。
///
/// 布尔值用开关拨；其余类型点「改」之后在顶部输入框里改，回车/保存才落盘——
/// 每行一个输入框会让 cpui 的焦点管理失控，而且一段里常有二十来行。
fn config_pane(
    ui: &mut Ui<'_>,
    section: &'static str,
    data: &mut SettingsData<'_>,
) -> SettingsAction {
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
}
