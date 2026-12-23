//! 设置页「子代理」栏：盘一盘当前工作区里的 Agent 定义，并且能增、删、改。
//!
//! 和「实体」栏（`entityview`）的区别：那边的字段表由后端随清单下发，界面不认字段；
//! 子代理的定义是**人写的一份 Markdown**，字段固定（名字/描述/提示词/模型/工具/权限），
//! 而且提示词正文就是核心内容，必须给一块能滚动、能敲几百行的编辑区，所以这里单独画。
//!
//! 写盘位置只有一处：工作区 `.omnicrawl/agents/<name>.md`。内置角色改不动、
//! 删不掉——在项目层立一份同名文件，按发现顺序（项目 > 兼容 > 用户 > 内置）
//! 就把内置那份压住了，随包分发的模板一个字都不用碰。

use cpui::{IconName, Style, Ui};

use serde_json::Value;

/// 一条 Agent 定义（发现器给出的最终结果）。
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    /// `project` / `project-compat` / `user` / `builtin`。
    pub source: String,
    pub path: String,
    pub model: String,
    pub tools: Vec<String>,
    pub permission_mode: String,
    pub prompt: String,
    pub prompt_chars: usize,
}

impl AgentDefinition {
    /// 来源的中文标签：同名的两个文件，界面得说清眼前这份是谁的。
    pub fn source_label(&self) -> &'static str {
        match self.source.as_str() {
            "project" => "项目",
            "project-compat" => "项目·兼容",
            "user" => "用户",
            "builtin" => "内置",
            _ => "其他",
        }
    }

    /// 内置的不能删，只能靠同名文件覆盖。
    pub fn builtin(&self) -> bool {
        self.source == "builtin"
    }

    /// 一行配置摘要：模型、工具数、权限，省得每次点进去才知道配了什么。
    pub fn summary(&self) -> String {
        let model = if self.model.trim().is_empty() {
            "继承模型".to_string()
        } else {
            self.model.trim().to_string()
        };
        let tools = if self.tools.is_empty() {
            "全部工具".to_string()
        } else {
            format!("{} 个工具", self.tools.len())
        };
        let mode = if self.permission_mode.trim().is_empty() {
            String::new()
        } else {
            format!(" · {}", self.permission_mode.trim())
        };
        format!("{model} · {tools}{mode} · 提示词 {} 字", self.prompt_chars)
    }
}

/// 整栏的数据：定义清单 + 发现阶段的诊断 + 写入目录。
pub struct AgentCatalog {
    pub definitions: Vec<AgentDefinition>,
    pub diagnostics: Vec<String>,
    pub directory: String,
}

impl AgentCatalog {
    pub fn from_json(value: &Value) -> AgentCatalog {
        let definitions = value
            .get("definitions")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| AgentDefinition {
                        name: text_of(item, "name"),
                        description: text_of(item, "description"),
                        source: text_of(item, "source"),
                        path: text_of(item, "path"),
                        model: text_of(item, "model"),
                        tools: item
                            .get("tools")
                            .and_then(Value::as_array)
                            .map(|tools| {
                                tools
                                    .iter()
                                    .filter_map(|tool| tool.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        permission_mode: text_of(item, "permissionMode"),
                        prompt: text_of(item, "prompt"),
                        prompt_chars: item
                            .get("promptChars")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let diagnostics = value
            .get("diagnostics")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        let path = text_of(item, "path");
                        let message = text_of(item, "message");
                        if path.is_empty() {
                            message
                        } else {
                            format!("{message}（{path}）")
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        AgentCatalog {
            definitions,
            diagnostics,
            directory: text_of(value, "directory"),
        }
    }
}

/// 正在编辑的子代理：`original` 是编辑时的原名（新增时为 `None`）。
#[derive(Clone)]
pub struct Draft {
    pub original: Option<String>,
    pub name: String,
    pub description: String,
    pub prompt: String,
    pub model: String,
    /// 逗号分隔的原始文本，提交前由后端拆开（界面上不摆一排芯片）。
    pub tools: String,
    pub permission_mode: String,
}

impl Draft {
    pub fn blank() -> Draft {
        Draft {
            original: None,
            name: String::new(),
            description: String::new(),
            prompt: String::new(),
            model: String::new(),
            tools: String::new(),
            permission_mode: "standard".to_string(),
        }
    }

    /// 点「改」之后表单里填的内容：把这份定义原样铺开。
    pub fn of(definition: &AgentDefinition) -> Draft {
        Draft {
            original: Some(definition.name.clone()),
            name: definition.name.clone(),
            description: definition.description.clone(),
            prompt: definition.prompt.clone(),
            model: definition.model.clone(),
            tools: definition.tools.join(", "),
            permission_mode: if definition.permission_mode.trim().is_empty() {
                "standard".to_string()
            } else {
                definition.permission_mode.trim().to_string()
            },
        }
    }
}

/// 一栏里点出来的动作。
pub enum Action {
    None,
    Refresh,
    New,
    Edit(String),
    Save,
    Cancel,
    /// 第一次点「删」：先变成「确认删除」，再点才真删。
    ArmDelete(String),
    Delete(String),
}

/// 画一栏。
///
/// 布局刻意不用卡片：整栏就是「标题行 → 说明 → 表单（在编辑时）→ 定义逐条」，
/// 条与条之间用分隔线，跟设置页其它栏保持一致的高信息密度。
#[allow(clippy::too_many_arguments)]
pub fn pane(
    ui: &mut Ui<'_>,
    data: &AgentCatalog,
    draft: Option<&mut Draft>,
    error: &str,
    busy: bool,
    pending_delete: Option<&str>,
) -> Action {
    let theme = ui.theme();
    let mut action = Action::None;

    ui.row().w_fill().items_center().gap(8).children(|ui| {
        ui.text("子代理").text_sm().font_bold();
        ui.text(format_args!("{} 个", data.definitions.len()))
            .text_sm()
            .muted();
        ui.spacer();
        if ui
            .button("新建")
            .small()
            .primary()
            .icon(IconName::Plus)
            .clicked()
        {
            action = Action::New;
        }
        if ui
            .button("重新读取")
            .small()
            .icon(IconName::Refresh)
            .clicked()
        {
            action = Action::Refresh;
        }
    });
    ui.text("子代理是一份 Markdown：文件头写名字/描述/模型/工具，正文就是它的整段系统提示词。界面只写项目层，内置角色用同名文件覆盖。")
        .text_sm()
        .muted();
    if !data.directory.is_empty() {
        ui.row().gap(6).items_center().children(|ui| {
            ui.text("写入").text_sm().muted();
            ui.text(data.directory.as_str())
                .mono()
                .text_sm()
                .muted()
                .truncate();
        });
    }
    if !error.is_empty() {
        ui.alert(error).danger().title("子代理没有保存");
    }
    for line in &data.diagnostics {
        ui.alert(line.as_str()).warning().title("定义文件解析失败");
    }

    // 表单摆在清单上方：提示词动辄几百行，放在末尾就得先滚过全部条目才够得着。
    let mut editing: Option<String> = None;
    if let Some(draft) = draft {
        editing = draft.original.clone();
        let inner = draw_form(ui, data, draft, busy);
        if !matches!(inner, Action::None) {
            action = inner;
        }
    }

    if data.definitions.is_empty() {
        ui.empty("这个工作区还没有子代理定义")
            .icon(IconName::Settings);
        return action;
    }

    for definition in &data.definitions {
        let arming = pending_delete == Some(definition.name.as_str());
        ui.container(Style::column().w_fill().py(8).gap(3)).children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.text(definition.name.as_str())
                    .text_sm()
                    .font_bold()
                    .truncate()
                    .tooltip(definition.name.as_str());
                ui.text(definition.source_label())
                    .text_sm()
                    .text_color(if definition.builtin() {
                        theme.muted_foreground
                    } else {
                        theme.accent
                    });
                ui.spacer();
                if ui.button("改").small().clicked() {
                    action = Action::Edit(definition.name.clone());
                }
                if !definition.builtin() {
                    let mut button = ui
                        .button(if arming { "确认删除" } else { "删" })
                        .small()
                        .danger()
                        .icon(IconName::Trash);
                    if !arming {
                        button = button.outline();
                    }
                    if button.clicked() {
                        action = if arming {
                            Action::Delete(definition.name.clone())
                        } else {
                            Action::ArmDelete(definition.name.clone())
                        };
                    }
                }
            });
            if !definition.description.is_empty() {
                ui.text(definition.description.as_str())
                    .text_sm()
                    .truncate()
                    .tooltip(definition.description.as_str());
            }
            ui.text(definition.summary()).text_sm().muted();
            if !definition.path.is_empty() {
                ui.text(definition.path.as_str())
                    .mono()
                    .text_sm()
                    .muted()
                    .truncate()
                    .tooltip(definition.path.as_str());
            }
            if editing.as_deref() == Some(definition.name.as_str()) {
                ui.text("正在改这一条：表单在上面。")
                    .text_sm()
                    .text_color(theme.accent);
            }
        });
        ui.separator();
    }
    action
}

/// 表单：名字（编辑时锁死）、描述、提示词正文、模型、工具、权限。
fn draw_form(ui: &mut Ui<'_>, data: &AgentCatalog, draft: &mut Draft, busy: bool) -> Action {
    let mut result = Action::None;
    let editing = draft.original.clone();
    let title = match &editing {
        Some(name) => format!("改：{name}"),
        None => "新建子代理".to_string(),
    };

    ui.row().w_fill().items_center().gap(8).children(|ui| {
        ui.text(title.as_str()).text_sm().font_bold();
        if editing.is_some() {
            ui.text("（同名覆盖，名字不改）").text_sm().muted();
        }
        ui.spacer();
        if ui
            .button(if busy { "保存中…" } else { "保存" })
            .small()
            .primary()
            .loading(busy)
            .clicked()
            && !busy
        {
            result = Action::Save;
        }
        if ui.button("取消").small().clicked() {
            result = Action::Cancel;
        }
    });

    ui.form().children(|ui| {
        if editing.is_none() {
            ui.field("名字")
                .description("小写字母、数字、连字符；它就是文件名 <名字>.md。")
                .children(|ui| {
                    let _ = ui
                        .text_input(&mut draft.name)
                        .small()
                        .placeholder("code-review");
                });
        }
        ui.field("描述")
            .description("一句话说明它管什么：主 Agent 靠这句决定什么时候把活委派给它。")
            .children(|ui| {
                let _ = ui
                    .text_input(&mut draft.description)
                    .small()
                    .placeholder("审查改动的正确性与回归风险");
            });
        ui.field("模型")
            .description("留空＝继承主会话模型。")
            .children(|ui| {
                let _ = ui.text_input(&mut draft.model).small();
            });
        ui.field("工具")
            .description("逗号分隔的工具名；留空＝继承全部工具。")
            .children(|ui| {
                let _ = ui
                    .text_input(&mut draft.tools)
                    .small()
                    .placeholder("bash, powershell, Edit_file");
            });
        ui.field("权限")
            .description("delegated-read-only 只读委派 / explicit-command-allowlist 白名单命令 / standard 常规。")
            .children(|ui| {
                let options = [
                    ("standard", "standard"),
                    ("delegated-read-only", "delegated-read-only"),
                    (
                        "explicit-command-allowlist",
                        "explicit-command-allowlist",
                    ),
                ]
                .iter()
                .map(|(value, label)| (value.to_string(), label.to_string()))
                .collect::<Vec<_>>();
                let _ = ui.select(&mut draft.permission_mode, &options).small();
            });
    });

    ui.row().w_fill().items_center().gap(8).children(|ui| {
        ui.text("提示词").text_sm().font_bold();
        ui.text(format_args!("{} 字", draft.prompt.chars().count()))
            .text_sm()
            .muted();
        ui.text("（子代理的系统提示词正文）").text_sm().muted();
    });
    let _ = ui
        .textarea(&mut draft.prompt)
        .multiline(8)
        .placeholder("你是代码审查子代理。只读不改：先读改动，再按风险排序给出结论。");
    ui.text("提示词是这个文件的正文；改完保存后，下一次委派就按新内容生效。")
        .text_sm()
        .muted();
    // 落点只在新建时说一遍：编辑态里名字已锁、覆盖的是哪一份无需再解释。
    if editing.is_none() && !data.directory.is_empty() {
        ui.text(format_args!(
            "会写到 {}；同名文件直接覆盖。",
            data.directory
        ))
        .text_sm()
        .muted();
    }
    result
}

fn text_of(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}
