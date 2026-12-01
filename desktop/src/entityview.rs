//! 设置页的「对象」栏：模型库 / 渠道 / 向量 / 重排序 / 决策 / TTS 服务商。
//!
//! 和 `configview` 的分工：那边是「一个键一个值」的叶子（`config.toml` 的段），照着
//! `ConfigSection` 逐行铺开就行；这边是「一条记录十来个字段、能增能删、还能指定当前」
//! 的对象，字段表由后端随清单一起给（`/settings/entities/<集合>`），所以界面不写死
//! 任何字段——换一份清单就是换一份 `Pane`。
//!
//! 表单只开一份：`Draft` 里的 `values` 与 `fields` 同序，布尔与选项在行内直接点，
//! 其余走输入框。这样既不给每一行都塞输入框（cpui 的焦点按出现顺序定格），也不用
//! 为六份清单各写一遍表单。

use cpui::{IconName, Style, Ui};
use serde_json::Value;

/// 侧栏/标签用的六份清单，与后端 `Collection` 一一对应。
pub const COLLECTIONS: [(&str, &str); 6] = [
    ("models", "模型库"),
    ("channels", "渠道"),
    ("embeddings", "向量"),
    ("rerank", "重排序"),
    ("decisions", "决策"),
    ("tts", "TTS"),
];

/// 一个字段（后端给的字段表）。
pub struct Field {
    pub key: String,
    pub label: String,
    /// text / secret / bool / int / float / choice
    pub kind: String,
    pub hint: String,
    pub options: Vec<String>,
}

/// 清单里的一行。
pub struct Row {
    pub key: String,
    pub group: String,
    pub title: String,
    pub active: bool,
    pub values: Vec<String>,
}

/// 一份清单（字段表 + 行）。
pub struct Pane {
    pub collection: String,
    pub label: String,
    pub note: String,
    pub allows_new: bool,
    pub allows_delete: bool,
    pub fields: Vec<Field>,
    pub rows: Vec<Row>,
}

/// 正在编辑的表单：`original` 为空就是新增。
pub struct Draft {
    pub collection: String,
    pub original: Option<String>,
    pub values: Vec<String>,
}

/// 一栏里点出来的动作。
pub enum Action {
    None,
    /// 重新读这份清单。
    Refresh,
    /// 新开一张表单。
    New,
    /// 改某一行。
    Edit(String),
    /// 提交表单。
    Save,
    /// 丢弃表单。
    Cancel,
    /// 删某一行。
    Delete(String),
    /// 第一次点「删」：先变成「确认删除」，再点才真删（与会话页同一个规矩）。
    ArmDelete(String),
    /// 把某一行设成当前。
    Activate(String),
}

impl Pane {
    pub fn from_json(value: &Value) -> Option<Pane> {
        let collection = value.get("collection")?.as_str()?.to_string();
        let fields = value
            .get("fields")?
            .as_array()?
            .iter()
            .map(|item| Field {
                key: string_of(item, "key"),
                label: string_of(item, "label"),
                kind: string_of(item, "kind"),
                hint: string_of(item, "hint"),
                options: item
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect();
        let rows = value
            .get("rows")?
            .as_array()?
            .iter()
            .map(|item| Row {
                key: string_of(item, "key"),
                group: string_of(item, "group"),
                title: string_of(item, "title"),
                active: item.get("active").and_then(Value::as_bool).unwrap_or(false),
                values: item
                    .get("values")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| item.as_str().unwrap_or("").to_string())
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect();
        Some(Pane {
            collection,
            label: string_of(value, "label"),
            note: string_of(value, "note"),
            allows_new: value
                .get("allows_new")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            allows_delete: value
                .get("allows_delete")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            fields,
            rows,
        })
    }

    /// 新表单：键留空（让后端按名字派生），布尔给 `true`。
    pub fn blank_draft(&self) -> Draft {
        let values = self
            .fields
            .iter()
            .map(|field| match field.kind.as_str() {
                "bool" => "true".to_string(),
                _ => String::new(),
            })
            .collect();
        Draft {
            collection: self.collection.clone(),
            original: None,
            values,
        }
    }

    /// 改一行：把当前值铺进表单。
    pub fn draft_of(&self, row: &Row) -> Draft {
        let mut values = row.values.clone();
        values.resize(self.fields.len(), String::new());
        Draft {
            collection: self.collection.clone(),
            original: Some(row.key.clone()),
            values,
        }
    }

    /// 一行的副标题：把有值的文本字段串一行摘要，省得非要点进去才知道填了什么。
    pub fn summary(&self, row: &Row) -> String {
        let mut parts: Vec<String> = Vec::new();
        for (index, field) in self.fields.iter().enumerate() {
            if matches!(field.kind.as_str(), "bool" | "secret") {
                continue;
            }
            let value = row.values.get(index).map(String::as_str).unwrap_or("");
            if value.trim().is_empty() {
                continue;
            }
            parts.push(format!("{}={}", field.key, value.trim()));
            if parts.len() == 4 {
                break;
            }
        }
        parts.join("  ")
    }
}

fn string_of(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// 画一栏。
#[allow(clippy::too_many_arguments)]
pub fn pane(
    ui: &mut Ui<'_>,
    data: &Pane,
    draft: Option<&mut Draft>,
    error: &str,
    busy: bool,
    pending_delete: Option<&str>,
) -> Action {
    let theme = ui.theme();
    let mut action = Action::None;

    ui.row().w_fill().items_center().gap(8).children(|ui| {
        ui.text(data.label.as_str()).text_sm().font_bold();
        ui.text(format_args!("{} 条", data.rows.len()))
            .text_sm()
            .muted();
        ui.spacer();
        if data.allows_new && ui.button("新建").small().primary().icon(IconName::Plus).clicked() {
            action = Action::New;
        }
        if ui.button("重新读取").small().icon(IconName::Refresh).clicked() {
            action = Action::Refresh;
        }
    });
    if !data.note.is_empty() {
        ui.text(data.note.as_str()).text_sm().muted();
    }
    if !error.is_empty() {
        ui.text(error)
            .text_sm()
            .text_color(crate::ink::on(&theme, theme.background, theme.danger));
    }

    // 表单浮在最上面：改的时候不用滚到底找它。
    let mut editing_key: Option<String> = None;
    if let Some(draft) = draft {
        if draft.collection == data.collection {
            editing_key = draft.original.clone();
            let inner = draw_form(ui, data, draft, busy);
            if !matches!(inner, Action::None) {
                action = inner;
            }
        }
    }

    if data.rows.is_empty() {
        ui.empty("这份清单还是空的").icon(IconName::Settings);
        return action;
    }

    let mut group_now = String::new();
    for row in &data.rows {
        if row.group != group_now {
            group_now = row.group.clone();
            if !group_now.is_empty() {
                ui.text(group_now.as_str()).text_sm().muted();
            }
        }
        let editing = editing_key.as_deref() == Some(row.key.as_str());
        ui.container(
            Style::column()
                .w_fill()
                .px(10)
                .py(8)
                .gap(4)
                .rounded(theme.radius_sm)
                .bg(if row.active {
                    theme.muted
                } else {
                    theme.background
                }),
        )
        .children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.text(if row.active { "●" } else { "○" })
                    .text_sm()
                    .text_color(if row.active {
                        theme.accent
                    } else {
                        theme.muted_foreground
                    });
                ui.text(row.title.as_str()).text_sm().font_bold().truncate();
                ui.text(row.key.as_str()).mono().text_sm().muted().truncate();
                ui.spacer();
                if !row.active && ui.button("设为当前").small().clicked() {
                    action = Action::Activate(row.key.clone());
                }
                if ui.button("改").small().clicked() {
                    action = Action::Edit(row.key.clone());
                }
                if data.allows_delete {
                    // 删是一次性动作，代价却是改一份配置：先变成「确认删除」再点才算数。
                    let arming = pending_delete == Some(row.key.as_str());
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
                            Action::Delete(row.key.clone())
                        } else {
                            Action::ArmDelete(row.key.clone())
                        };
                    }
                }
            });
            let summary = data.summary(row);
            if !summary.is_empty() {
                ui.text(summary).text_sm().muted().truncate();
            }
            if editing {
                ui.text("正在改这一条：表单在上面。")
                    .text_sm()
                    .text_color(theme.accent);
            }
        });
    }
    action
}

/// 表单：一行一个字段，布尔点开关、选项点标签、其余给输入框。
fn draw_form(ui: &mut Ui<'_>, data: &Pane, draft: &mut Draft, busy: bool) -> Action {
    let theme = ui.theme();
    let mut result = Action::None;
    let title = match &draft.original {
        Some(key) => format!("改：{key}"),
        None => format!("新建{}", data.label),
    };
    ui.container(
        Style::column()
            .w_fill()
            .p(12)
            .gap(8)
            .rounded(theme.radius_sm)
            .bg(theme.muted),
    )
    .children(|ui| {
        // 保存/取消放在表头：一屏十几个字段，按钮压在最底下就得先滚一段才点得到。
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            ui.text(title.as_str()).text_sm().font_bold();
            ui.spacer();
            // 提交中：按钮转圈，顺带挡住连点（后端也会挡，但别让它发两遍）。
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
        for (index, field) in data.fields.iter().enumerate() {
            if index >= draft.values.len() {
                break;
            }
            let mut slot = std::mem::take(&mut draft.values[index]);
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.container(Style::row().w(120.0)).children(|ui| {
                    ui.text(field.label.as_str()).text_sm();
                });
                match field.kind.as_str() {
                    "bool" => {
                        // 拨到哪边就是哪边的值：比「开/关」按钮少猜一次当前状态。
                        let mut on = slot == "true";
                        if ui.switch(&mut on, "").changed() {
                            slot = if on { "true" } else { "false" }.to_string();
                        }
                    }
                    "choice" => {
                        if field.options.is_empty() {
                            let _ = ui.text_input(&mut slot).small();
                        } else {
                            for option in &field.options {
                                let label = if option.is_empty() {
                                    "（空）".to_string()
                                } else {
                                    option.clone()
                                };
                                let mut button = ui.button(label).small();
                                if &slot == option {
                                    button = button.primary();
                                }
                                if button.clicked() {
                                    slot = option.clone();
                                }
                            }
                        }
                    }
                    "secret" => {
                        // 值本身已经是 `******` 掩码，输入框再按密码样式显示一遍：
                        // 眼睛图标点开才看得见自己敲了什么，不会把凭据明晃晃摆在屏幕上。
                        let _ = ui
                            .text_input(&mut slot)
                            .small()
                            .w(320.0)
                            .password()
                            .revealable();
                    }
                    _ => {
                        let _ = ui.text_input(&mut slot).small();
                    }
                }
            });
            if !field.hint.is_empty() {
                ui.text(format!("　{}", field.hint)).text_sm().muted();
            }
            draft.values[index] = slot;
        }
        ui.text("凭据显示 ****** 表示已配置；留着不动就是不改。")
            .text_sm()
            .muted();
    });
    result
}
